//! GFS retention: of one VM's runs keep the newest run of each of the newest 7 days, 4 ISO weeks
//! (Monday to Sunday, UTC), 6 months and 1 year. A run kept by any rule is kept.

use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Policy {
    pub daily: usize,
    pub weekly: usize,
    pub monthly: usize,
    pub annual: usize,
}

pub const POLICY: Policy = Policy {
    daily: 7,
    weekly: 4,
    monthly: 6,
    annual: 1,
};

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// (year, month, day) of a run stamp `YYYYMMDD-HHMMSS`.
fn ymd(run: &str) -> Option<(i64, i64, i64)> {
    Some((
        run.get(0..4)?.parse().ok()?,
        run.get(4..6)?.parse().ok()?,
        run.get(6..8)?.parse().ok()?,
    ))
}

/// A rule's count and the key that puts a (year, month, day) into its bucket.
type Bucket = (usize, fn(&(i64, i64, i64)) -> i64);

/// The runs to keep. Runs whose stamp does not parse are kept (never deleted on a guess).
pub fn keep(runs: &[String], p: Policy) -> BTreeSet<String> {
    let mut keep = BTreeSet::new();
    let mut parsed = Vec::new();
    for r in runs {
        match ymd(r) {
            Some(t) if crate::util::valid_stamp(r) => parsed.push((r.clone(), t)),
            _ => {
                keep.insert(r.clone());
            }
        }
    }
    let buckets: [Bucket; 4] = [
        (p.daily, |&(y, m, d)| days_from_civil(y, m, d)),
        (p.weekly, |&(y, m, d)| {
            let days = days_from_civil(y, m, d);
            days - (days + 3).rem_euclid(7)
        }),
        (p.monthly, |&(y, m, _)| y * 12 + m),
        (p.annual, |&(y, _, _)| y),
    ];
    for (n, key) in buckets {
        let mut newest: BTreeMap<i64, &String> = BTreeMap::new();
        for (r, t) in &parsed {
            let k = key(t);
            let e = newest.entry(k).or_insert(r);
            if r.as_str() > e.as_str() {
                *e = r;
            }
        }
        for (_, r) in newest.iter().rev().take(n) {
            keep.insert((*r).clone());
        }
    }
    keep
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daily(from: (i64, i64, i64), n: i64) -> Vec<String> {
        let start = days_from_civil(from.0, from.1, from.2);
        (0..n)
            .map(|i| {
                let t = ((start + i) * 86_400) as u64;
                format!("{}-070000", &crate::util::stamp(t)[..8])
            })
            .collect()
    }

    #[test]
    fn a_year_of_dailies() {
        let runs = daily((2026, 1, 1), 365);
        let k = keep(&runs, POLICY);
        // Newest 7 days.
        for r in &runs[358..] {
            assert!(k.contains(r), "{r}");
        }
        // 2026-12-31 is the newest of its week, month and year.
        assert!(k.contains("20261231-070000"));
        // Sundays end ISO weeks: 2026-12-27, 12-20, 12-13 (12-06 is the 4th week back).
        for r in ["20261227-070000", "20261220-070000", "20261213-070000"] {
            assert!(k.contains(r), "{r}");
        }
        // Month ends: Nov, Oct, Sep, Aug, Jul.
        for r in [
            "20261130-070000",
            "20261031-070000",
            "20260930-070000",
            "20260731-070000",
        ] {
            assert!(k.contains(r), "{r}");
        }
        assert!(!k.contains("20260630-070000"));
        assert!(!k.contains("20260115-070000"));
        assert!(k.len() <= 7 + 4 + 6 + 1);
    }

    #[test]
    fn several_runs_a_day_keep_the_newest() {
        let runs = vec![
            "20261116-010000".to_string(),
            "20261116-130000".to_string(),
            "20261115-010000".to_string(),
        ];
        let k = keep(&runs, POLICY);
        assert!(k.contains("20261116-130000"));
        assert!(!k.contains("20261116-010000"));
        assert!(k.contains("20261115-010000"));
    }

    #[test]
    fn unparseable_runs_are_kept() {
        let k = keep(&["garbage".to_string()], POLICY);
        assert!(k.contains("garbage"));
    }

    #[test]
    fn iso_weeks_start_monday() {
        // 2026-11-16 is a Monday, 2026-11-15 a Sunday.
        let wk = |y, m, d| {
            let days = days_from_civil(y, m, d);
            days - (days + 3).rem_euclid(7)
        };
        assert_eq!(wk(2026, 11, 16), wk(2026, 11, 22));
        assert_ne!(wk(2026, 11, 15), wk(2026, 11, 16));
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 11, 15), 20_772);
    }
}
