//! Shared instance configuration, ownership, lifecycle, and health primitives.

pub mod config;
pub mod health;
pub mod home;
pub mod lifecycle;
pub mod metadata;
pub mod metadata_cache;
pub mod provider_credentials;
pub mod state;
pub mod token;

use serde::{Deserialize, Serialize};

/// Stable machine-readable code used by CLI errors and degraded service causes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    NotFound,
    WorkspaceOverloaded,
    StaleRevision,
    InvalidConfig,
    RestartRequired,
    InstanceBusy,
    Unavailable,
    CriticalFailure,
    DeadlineExpired,
    DependencyUnavailable,
    ProviderCredentialMissing,
    ProviderCredentialInvalid,
    ContextOverflow,
    SummaryFailed,
    SessionBusy,
    IdempotencyConflict,
}

impl ErrorCode {
    /// Returns the spelling used in diagnostics and the local control protocol.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::NotFound => "not_found",
            Self::WorkspaceOverloaded => "workspace_overloaded",
            Self::StaleRevision => "stale_revision",
            Self::InvalidConfig => "invalid_config",
            Self::RestartRequired => "restart_required",
            Self::InstanceBusy => "instance_busy",
            Self::Unavailable => "unavailable",
            Self::CriticalFailure => "critical_failure",
            Self::DeadlineExpired => "deadline_expired",
            Self::DependencyUnavailable => "dependency_unavailable",
            Self::ProviderCredentialInvalid => "provider_credential_invalid",
            Self::ProviderCredentialMissing => "provider_credential_missing",
            Self::ContextOverflow => "context_overflow",
            Self::SummaryFailed => "summary_failed",
            Self::SessionBusy => "session_busy",
            Self::IdempotencyConflict => "idempotency_conflict",
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error with a stable code and a diagnostic intended for a human reader.
#[derive(Debug, Serialize, Deserialize)]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
}

impl Error {
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, message)
    }

    pub fn invalid_config(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidConfig, message)
    }

    pub fn critical(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::CriticalFailure, message)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unavailable, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn deadline_expired(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::DeadlineExpired, message)
    }

    /// Constructs an error without altering its machine-readable code.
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
