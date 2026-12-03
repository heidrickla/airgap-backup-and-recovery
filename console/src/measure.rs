//! A measurement: a value or unknown, the time it was read and what read it. Whether it is
//! current is judged where it is shown, against the interval its source refreshes in
//! (`fresh`), and never stored, so a figure that stops being refreshed turns stale on its own.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Measured<T> {
    /// None when unknown: never read, or the read failed (`why` says).
    pub value: Option<T>,
    /// When the value was read; a value kept over a failed read keeps its own time.
    pub at: Option<i64>,
    /// The source or key family that read it.
    pub by: String,
    /// Why the value is unknown, or why the last read did not refresh it.
    pub why: String,
    /// Seconds after `at` within which the value is current.
    pub every: i64,
}

impl<T> Default for Measured<T> {
    fn default() -> Self {
        Measured {
            value: None,
            at: None,
            by: String::new(),
            why: String::new(),
            every: 0,
        }
    }
}

impl<T> Measured<T> {
    pub fn known(value: T, at: i64, by: &str, every: i64) -> Self {
        Measured {
            value: Some(value),
            at: Some(at),
            by: by.into(),
            why: String::new(),
            every,
        }
    }

    pub fn unknown(by: &str, why: impl Into<String>) -> Self {
        Measured {
            by: by.into(),
            why: why.into(),
            ..Default::default()
        }
    }

    /// A figure derived from this read: unknown when the read is, or when `value` is None
    /// (a part failed, `why`); otherwise with this read's time, source and interval.
    pub fn and<U>(&self, value: Option<U>, why: &str) -> Measured<U> {
        let value = value.filter(|_| self.value.is_some());
        Measured {
            why: match (&self.value, &value) {
                (None, _) => self.why.clone(),
                (_, None) => why.into(),
                _ => String::new(),
            },
            value,
            at: self.at,
            by: self.by.clone(),
            every: self.every,
        }
    }

    /// When a figure current at `now` stops being current; None when it is not current.
    pub fn expires(&self, now: i64) -> Option<i64> {
        self.fresh(now).then(|| self.at.unwrap_or(0) + self.every)
    }

    /// Known, and read within its interval of `now`.
    pub fn fresh(&self, now: i64) -> bool {
        self.value.is_some() && self.at.is_some_and(|a| now - a <= self.every)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_measurement_turns_stale_by_its_own_interval_and_unknown_is_never_fresh() {
        let m = Measured::known(5u64, 1_000, "x", 60);
        assert!(m.fresh(1_060) && !m.fresh(1_061));
        assert!(!Measured::<u64>::unknown("x", "failed").fresh(1_000));
        assert!(!m.and::<u64>(None, "part failed").fresh(1_000));
        let unread = Measured::<()>::unknown("x", "never listed").and(Some(3u64), "");
        assert_eq!((unread.value, unread.why.as_str()), (None, "never listed"));
        let back: Measured<u64> =
            serde_json::from_value(serde_json::to_value(&m).unwrap()).unwrap();
        assert_eq!(back, m);
        let old: Measured<u64> = serde_json::from_str("{}").unwrap();
        assert!(old.value.is_none() && !old.fresh(0));
    }
}
