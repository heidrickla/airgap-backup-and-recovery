//! Numeric status shared by the workstation writer and the Console reporter.

use serde::{Deserialize, Serialize};

pub const JOURNAL_PREFIX: &str = "AIRGAP_WORKSTATION_PROGRESS ";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Counting,
    Processing,
    PreparingVerification,
    Verifying,
    Publishing,
    Committed,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Count {
    pub done: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FinalTiming {
    pub after_processing_seconds: u64,
    pub publishing_seconds: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Progress {
    pub phase: Phase,
    pub sampled_at: u64,
    pub bytes: Option<Count>,
    pub entries: Option<Count>,
    pub packs: Option<Count>,
    pub eta_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_eta_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_timing: Option<FinalTiming>,
}

impl Progress {
    pub fn valid(&self) -> bool {
        let source = self.bytes.is_some() && self.entries.is_some();
        let counts = match self.phase {
            Phase::Counting => {
                self.bytes.is_none() && self.entries.is_none() && self.packs.is_none()
            }
            Phase::Processing | Phase::PreparingVerification => source && self.packs.is_none(),
            Phase::Verifying | Phase::Publishing | Phase::Committed => {
                source && self.packs.is_some()
            }
        };
        counts
            && self.sampled_at > 0
            && [self.bytes, self.entries, self.packs]
                .into_iter()
                .flatten()
                .all(|c| c.done <= c.total)
            && [self.eta_seconds, self.completion_eta_seconds]
                .into_iter()
                .flatten()
                .all(|s| {
                    s > 0
                        && s <= 30 * 86_400
                        && matches!(self.phase, Phase::Processing | Phase::Verifying)
                })
            && self.final_timing.is_none_or(|timing| {
                self.phase == Phase::Committed
                    && timing.publishing_seconds <= timing.after_processing_seconds
                    && timing.after_processing_seconds <= 30 * 86_400
            })
    }
}
