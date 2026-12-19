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
    fn estimate_message(&self, text: &str) -> u64;
    fn estimate_exchange(&self, exchange: &Exchange<'_>) -> u64;
    fn estimate_receipt(&self, receipt: &ToolReceipt<'_>) -> u64;
    fn name(&self) -> &'static str;
    fn version(&self) -> u32;
}

/// Provider-independent preflight heuristic. Count UTF-8 bytes across each
/// message before rounding and keep framing separate from streamed output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ByteEstimate;

impl ByteEstimate {
    pub fn text_bytes(bytes: u64) -> u64 {
        bytes.div_ceil(4)
    }

    pub fn message_bytes(bytes: u64) -> u64 {
        Self::text_bytes(bytes) + 5
    }
}

impl TokenEstimate for ByteEstimate {
    fn estimate_message(&self, text: &str) -> u64 {
        Self::message_bytes(text.len() as u64)
    }

    fn estimate_exchange(&self, exchange: &Exchange<'_>) -> u64 {
        Self::text_bytes((exchange.tool().len() + exchange.call_id().len()) as u64)
            + self.estimate_message(exchange.arguments())
            + exchange.result().map_or(0, |r| self.estimate_message(r))
    }

    fn estimate_receipt(&self, receipt: &ToolReceipt<'_>) -> u64 {
        self.estimate_message("Historical tool receipt")
            + Self::text_bytes(
                (receipt.tool.len()
                    + receipt.call_id.len()
                    + receipt.outcome.len()
                    + receipt.effect.len()) as u64,
            )
            + receipt
                .references
                .iter()
                .map(|s| Self::text_bytes(s.len() as u64))
                .sum::<u64>()
            + 1
    }

    fn name(&self) -> &'static str {
        "utf8_bytes"
    }
    fn version(&self) -> u32 {
        2
    }
}

/// Track only byte totals before middleware. Fragment boundaries do not
/// affect the estimate, and private reasoning stays separate from the reply.
#[derive(Default)]
pub struct OutputEstimate {
    text: u64,
    reasoning: u64,
}

impl OutputEstimate {
    pub fn push_text(&mut self, delta: &str) {
        self.text = self.text.saturating_add(delta.len() as u64);
    }

    pub fn push_reasoning(&mut self, delta: &str) {
        self.reasoning = self.reasoning.saturating_add(delta.len() as u64);
    }

    pub fn tokens(&self) -> u64 {
        ByteEstimate::text_bytes(self.text) + ByteEstimate::text_bytes(self.reasoning)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_bytes_and_message_framing_for_multilingual_text() {
        let estimator = ByteEstimate;
        assert_eq!(estimator.estimate_message(""), 5);
        assert_eq!(estimator.estimate_message("hello"), 7);
        assert_eq!(estimator.estimate_message("é"), 6);
        assert_eq!(estimator.estimate_message("你好"), 7);
        assert_eq!(estimator.estimate_message("🦫"), 6);
        assert_eq!(estimator.name(), "utf8_bytes");
        assert_eq!(estimator.version(), 2);
    }

    #[test]
    fn stream_counts_whole_channels_without_message_framing() {
        let mut estimate = OutputEstimate::default();
        assert_eq!(estimate.tokens(), 0);
        estimate.push_text("a");
        estimate.push_reasoning("é");
        estimate.push_text("bcd");
        assert_eq!(estimate.tokens(), 2);
        estimate.push_text("🦫");
        estimate.push_reasoning("xyz");
        assert_eq!(estimate.tokens(), 4);
    }
}
