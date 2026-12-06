//! Context selection, budgeting, compaction, and provenance.
//!
//! The ARE supplies read-only source records. This crate transforms them into
//! disposable context plans without HTTP, Axum, or direct database access.
//! The context-manager slice defines the source and plan APIs.
