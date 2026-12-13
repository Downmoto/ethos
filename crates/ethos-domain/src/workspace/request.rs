//! Inputs to the workspace's per-attempt model ledger.

use ethos_core::metadata::ModelMetadataSnapshot;
use model_provider::{generation::Usage, provider::PreparedGeneration};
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

/// The encoded body is captured directly from the adapter before credentials are applied.
pub struct RequestSnapshot<'a> {
    pub purpose: Purpose,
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
