//! Inputs to the workspace's per-attempt model ledger.

use ethos_core::metadata::ModelMetadataSnapshot;
pub use model_provider::generation::Usage;
use model_provider::provider::PreparedGeneration;
use serde_json::Value;

#[derive(Clone, Copy)]
pub enum Purpose {
    Generation,
    Summary,
}

impl Purpose {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Generation => "generation",
            Self::Summary => "summary",
        }
    }
}

/// SQLite stores signed integers. Each usage breakdown belongs to its total.
pub fn valid_usage(usage: &Usage) -> bool {
    i64::try_from(usage.input_tokens).is_ok()
        && i64::try_from(usage.output_tokens).is_ok()
        && usage
            .cached_input_tokens
            .is_none_or(|n| n <= usage.input_tokens)
        && usage
            .reasoning_output_tokens
            .is_none_or(|n| n <= usage.output_tokens)
}

/// The encoded body is captured directly from the adapter before credentials are applied.
pub struct RequestSnapshot<'a> {
    pub purpose: Purpose,
    /// Original encoding when outbound middleware changed the request.
    pub assembly: Option<&'a PreparedGeneration>,
    pub generation: &'a PreparedGeneration,
    pub sources: &'a [Value],
    pub budget: &'a Value,
    pub input_tokens_estimate: u64,
    pub metadata: &'a ModelMetadataSnapshot,
}

#[derive(Clone, Copy, Debug)]
pub struct RequestCompletion<'a> {
    pub request_id: &'a str,
    pub finish_reason: &'a str,
    pub usage: Option<&'a Usage>,
    /// Estimate from observed output, independent of the preflight reserve.
    pub output_tokens_estimate: Option<u64>,
}

pub const MAX_SUMMARY_CALLS: usize = 8;

/// A validated replacement for an inclusive range of complete turns.
#[derive(Debug)]
pub struct SummaryDraft {
    pub first: super::turn::TurnId,
    pub last: super::turn::TurnId,
    pub text: String,
    pub prompt_revision: String,
    pub source_ids: Vec<String>,
    pub parents: Vec<String>,
    pub before_tokens: u64,
    pub after_tokens: u64,
}

#[derive(Debug)]
pub struct StoredSummary {
    pub id: String,
    pub first_sequence: u64,
    pub last_sequence: u64,
    pub draft: SummaryDraft,
    pub superseded_by: Option<String>,
    pub provider: String,
    pub model: String,
    pub created_at: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_breakdowns_and_totals_must_fit_the_ledger() {
        let max = i64::MAX as u64;
        let mut usage = Usage {
            input_tokens: max,
            output_tokens: max,
            cached_input_tokens: Some(max),
            reasoning_output_tokens: Some(max),
        };
        assert!(valid_usage(&usage));
        usage.output_tokens -= 1;
        assert!(!valid_usage(&usage));
        usage.output_tokens = max + 1;
        assert!(!valid_usage(&usage));
    }
}
