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
