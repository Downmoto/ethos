//! Agent Runtime Engine: durable turns and provider-call orchestration.
//!
//! The ARE owns admission, session concurrency, durable transitions, and typed
//! middleware boundaries. Provider work and live subscribers run outside the
//! workspace database worker. Runtime implementation follows durable storage
//! and the context manager in the milestone sequence.
