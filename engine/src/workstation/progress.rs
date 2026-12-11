//! Count work in source units. Reporting is independent of the backup checkpoint and receipts.

use std::collections::VecDeque;
use std::io::Write;
use std::time::{Duration, Instant};

use crate::util::unix_now;
use crate::workstation_progress::{Count, FinalTiming, JOURNAL_PREFIX, Phase, Progress};

const REPORT_INTERVAL: Duration = Duration::from_secs(10);
const RATE_WINDOW: Duration = Duration::from_secs(120);
const MIN_SAMPLE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Meter {
    pub done_bytes: u64,
    pub done_entries: u64,
    pub done_packs: u64,
    pub total_bytes: u64,
    pub total_entries: u64,
    pub total_packs: u64,
    phase: Option<Phase>,
    verification_started: Option<Instant>,
    publishing_started: Option<Instant>,
    samples: VecDeque<(Instant, u64)>,
}

impl Meter {
    pub fn report(&mut self, phase: Phase) {
        let now = Instant::now();
        if self.phase != Some(phase) {
            self.phase = Some(phase);
            self.samples.clear();
            match phase {
                Phase::PreparingVerification => self.verification_started = Some(now),
                Phase::Publishing => self.publishing_started = Some(now),
                _ => {}
            }
        }
        if self
            .samples
            .back()
            .is_some_and(|(last, _)| now.duration_since(*last) < REPORT_INTERVAL)
        {
            return;
        }
        let bytes = (phase != Phase::Counting).then_some(Count {
            done: self.done_bytes,
            total: self.total_bytes,
        });
        let entries = (phase != Phase::Counting).then_some(Count {
            done: self.done_entries,
            total: self.total_entries,
        });
        let packs = matches!(
            phase,
            Phase::Verifying | Phase::Publishing | Phase::Committed
        )
        .then_some(Count {
            done: self.done_packs,
            total: self.total_packs,
        });
        let measured = match phase {
            Phase::Processing if self.total_bytes > 0 => bytes.unwrap(),
            Phase::Processing => entries.unwrap(),
            Phase::Verifying => packs.unwrap(),
            _ => Count::default(),
        };
        self.samples.push_back((now, measured.done));
        while self
            .samples
            .front()
            .is_some_and(|(time, _)| now.duration_since(*time) > RATE_WINDOW)
        {
            self.samples.pop_front();
        }
        let eta_seconds = self
            .samples
            .front()
            .and_then(|&(time, before)| estimate(measured, before, now.duration_since(time)));
        let final_timing = if phase == Phase::Committed {
            self.verification_started.zip(self.publishing_started).map(
                |(verification, publishing)| FinalTiming {
                    after_processing_seconds: now.duration_since(verification).as_secs(),
                    publishing_seconds: now.duration_since(publishing).as_secs(),
                },
            )
        } else {
            None
        };
        let report = Progress {
            phase,
            sampled_at: unix_now(),
            bytes,
            entries,
            packs,
            eta_seconds,
            completion_eta_seconds: None,
            final_timing,
        };
        if report.valid()
            && let Ok(json) = serde_json::to_string(&report)
        {
            let _ = writeln!(std::io::stderr().lock(), "{JOURNAL_PREFIX}{json}");
        }
    }

    pub fn packs_verified(&mut self, done: u64) {
        self.done_packs = done;
        self.report(Phase::Verifying);
    }
}

fn estimate(measured: Count, before: u64, span: Duration) -> Option<u64> {
    let added = measured.done.checked_sub(before).filter(|&n| n > 0)?;
    let left = measured
        .total
        .checked_sub(measured.done)
        .filter(|&n| n > 0)?;
    if span < MIN_SAMPLE {
        return None;
    }
    let seconds = ((left as f64 / added as f64) * span.as_secs_f64()).ceil() as u64;
    (seconds > 0 && seconds <= 30 * 86_400).then_some(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_measures_remaining_work_at_the_recent_rate() {
        let measured = Count {
            done: 70,
            total: 100,
        };
        assert_eq!(estimate(measured, 40, Duration::from_secs(60)), Some(60));
        assert_eq!(estimate(measured, 70, Duration::from_secs(60)), None);
        assert_eq!(estimate(measured, 40, Duration::from_secs(29)), None);
        assert_eq!(
            estimate(
                Count {
                    done: 100,
                    total: 100
                },
                80,
                Duration::from_secs(60)
            ),
            None
        );
    }
}
