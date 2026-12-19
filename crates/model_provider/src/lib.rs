//! Protocol-neutral model requests and provider adapters.
//!
//! This crate owns built-in providers, outbound transport, stream decoding, and
//! provider error classification.

pub mod generation;
pub mod metadata;
pub mod provider;
pub mod tokens;

use serde::{Deserialize, Serialize};

/// Stable classification for model-provider failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidConfig,
    InvalidMetadata,
    MetadataUnavailable,
    Authentication,
    RateLimit,
    Timeout,
    Unavailable,
    InvalidRequest,
    ContextOverflow,
    ModelNotFound,
    MalformedStream,
    Interrupted,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidConfig => "invalid_config",
            Self::InvalidMetadata => "invalid_metadata",
            Self::MetadataUnavailable => "metadata_unavailable",
            Self::Authentication => "authentication",
            Self::RateLimit => "rate_limit",
            Self::Timeout => "timeout",
            Self::Unavailable => "unavailable",
            Self::InvalidRequest => "invalid_request",
            Self::ContextOverflow => "context_overflow",
            Self::ModelNotFound => "model_not_found",
            Self::MalformedStream => "malformed_stream",
            Self::Interrupted => "interrupted",
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Provider error with a stable code and a credential-free diagnostic.
#[derive(Debug)]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Error {}
