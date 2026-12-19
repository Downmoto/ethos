//! Context selection, budgeting, compaction, and provenance.
//!
//! The ARE supplies read-only source records. This crate transforms them into
//! disposable context plans without HTTP, Axum, or direct database access.

mod compaction;
mod plan;
mod source;

pub use compaction::*;
pub use plan::*;
pub use source::*;

/// Text estimation contract used by context budgeting. Implementations include
/// their per-message protocol allowance and identify the algorithm in snapshots.
pub trait TokenEstimate {
    /// Fixed protocol tokens charged once per request, outside message costs.
    fn request_overhead(&self) -> u64 {
        0
    }
    fn estimate_message(&self, text: &str) -> u64;
    fn estimate_exchange(&self, exchange: &Exchange<'_>) -> u64;
    fn estimate_receipt(&self, receipt: &ToolReceipt<'_>) -> u64;
    fn name(&self) -> &'static str;
    fn version(&self) -> u32;
}

/// Conservative text estimate: one token per UTF-8 byte plus eight tokens for
/// each message's role and framing. This is a heuristic, separate from usage
/// reported by the provider, and carries a version for historical inspection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ByteEstimate;

impl ByteEstimate {
    pub fn message_bytes(bytes: u64) -> u64 {
        bytes.saturating_add(8)
    }
}

impl TokenEstimate for ByteEstimate {
    fn estimate_message(&self, text: &str) -> u64 {
        Self::message_bytes(text.len() as u64)
    }

    fn estimate_exchange(&self, exchange: &Exchange<'_>) -> u64 {
        exchange.tool().len() as u64
            + exchange.call_id().len() as u64
            + self.estimate_message(exchange.arguments())
            + exchange.result().map_or(0, |r| self.estimate_message(r))
    }

    fn estimate_receipt(&self, receipt: &ToolReceipt<'_>) -> u64 {
        self.estimate_message("Historical tool receipt")
            + receipt.tool.len() as u64
            + receipt.call_id.len() as u64
            + receipt.outcome.len() as u64
            + receipt.effect.len() as u64
            + receipt
                .references
                .iter()
                .map(|s| s.len() as u64)
                .sum::<u64>()
            + 1
    }

    fn name(&self) -> &'static str {
        "utf8_bytes"
    }
    fn version(&self) -> u32 {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_bytes_and_message_framing_for_multilingual_text() {
        let estimator = ByteEstimate;
        assert_eq!(estimator.estimate_message(""), 8);
        assert_eq!(estimator.estimate_message("hello"), 13);
        assert_eq!(estimator.estimate_message("é"), 10);
        assert_eq!(estimator.estimate_message("你好"), 14);
        assert_eq!(estimator.estimate_message("🦫"), 12);
        assert_eq!(estimator.name(), "utf8_bytes");
        assert_eq!(estimator.version(), 1);
    }
}
