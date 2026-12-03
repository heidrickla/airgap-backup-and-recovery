//! Compression ratios from measured pairs only. A missing or zero size gives no ratio, never a guess.

/// `raw / stored`, e.g. 2.4 for 2.4:1. None when either size is unknown or zero.
pub fn ratio(raw: Option<u64>, stored: Option<u64>) -> Option<f64> {
    match (raw, stored) {
        (Some(r), Some(s)) if r > 0 && s > 0 => Some(r as f64 / s as f64),
        _ => None,
    }
}

/// Bytes saved by the compression: raw minus stored. Negative when the stored copy is larger.
pub fn saved(raw: Option<u64>, stored: Option<u64>) -> Option<i64> {
    match (raw, stored) {
        (Some(r), Some(s)) if r > 0 && s > 0 => Some(r as i64 - s as i64),
        _ => None,
    }
}

pub fn label(r: Option<f64>) -> String {
    match r {
        Some(v) if v.is_finite() => format!("{v:.1}:1"),
        _ => "n/a".to_string(),
    }
}

/// Ratio of summed pairs: only pairs where both sides are known count on either side.
pub fn total<I: IntoIterator<Item = (Option<u64>, Option<u64>)>>(
    pairs: I,
) -> (u64, u64, Option<f64>) {
    let (mut raw, mut stored) = (0u64, 0u64);
    for (r, s) in pairs {
        if let (Some(r), Some(s)) = (r, s)
            && r > 0
            && s > 0
        {
            raw += r;
            stored += s;
        }
    }
    (raw, stored, ratio(Some(raw), Some(stored)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_pair() {
        assert_eq!(
            label(ratio(Some(11_371_742_736), Some(3_254_297_088))),
            "3.5:1"
        );
        assert_eq!(saved(Some(10), Some(4)), Some(6));
    }

    #[test]
    fn zero_or_missing_is_na() {
        for (r, s) in [
            (Some(0), Some(5)),
            (Some(5), Some(0)),
            (None, Some(5)),
            (Some(5), None),
            (None, None),
        ] {
            assert_eq!(ratio(r, s), None);
            assert_eq!(saved(r, s), None);
            assert_eq!(label(ratio(r, s)), "n/a");
        }
    }

    #[test]
    fn totals_skip_unmeasured_pairs() {
        let (raw, stored, r) = total([(Some(30), Some(10)), (None, Some(50)), (Some(6), Some(0))]);
        assert_eq!((raw, stored), (30, 10));
        assert_eq!(label(r), "3.0:1");
        assert_eq!(total(Vec::new()).2, None);
    }
}
