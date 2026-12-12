//! Context selection, budgeting, compaction, and provenance.
//!
//! The ARE supplies read-only source records. This crate transforms them into
//! disposable context plans without HTTP, Axum, or direct database access.
//! The context-manager slice defines the source and plan APIs.

/// Text estimation contract used by context budgeting. Implementations include
/// their per-message protocol allowance and identify the algorithm in snapshots.
pub trait TokenEstimate {
    fn estimate_message(&self, text: &str) -> u64;
    fn name(&self) -> &'static str;
    fn version(&self) -> u32;
}

/// Conservative text estimate: one token per UTF-8 byte plus eight tokens for
/// each message's role and framing. This is a heuristic, separate from usage
/// reported by the provider, and carries a version for historical inspection.
#[derive(Clone, Copy, Debug, Default)]
pub struct ByteEstimate;

impl TokenEstimate for ByteEstimate {
    fn estimate_message(&self, text: &str) -> u64 {
        (text.len() as u64).saturating_add(8)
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
