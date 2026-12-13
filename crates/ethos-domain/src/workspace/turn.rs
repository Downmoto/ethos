//! Workspace-local turn identity, lifecycle operations and event payloads.

use ethos_core::{Error, ErrorCode};
use std::{fmt, str::FromStr};
use uuid::Uuid;

/// Canonical ID assigned to one durable turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TurnId(Uuid);

impl TurnId {
    pub(super) fn generate() -> Self {
        Self(Uuid::new_v4())
    }
}

impl FromStr for TurnId {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        let invalid = || Error::new(ErrorCode::InvalidRequest, "invalid turn ID");
        let id = Uuid::parse_str(text).map_err(|_| invalid())?;
        if id.to_string() != text {
            return Err(invalid());
        }
        Ok(Self(id))
    }
}

impl fmt::Display for TurnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Only a newly admitted turn starts execution.
#[derive(Debug, PartialEq, Eq)]
pub enum TurnAdmission {
    Created(TurnId),
    Replay(TurnId),
}

#[derive(serde::Serialize)]
pub(super) struct TextEvent<'a> {
    pub text: &'a str,
}

/// A single durable operation on the session's active turn.
#[derive(Debug)]
pub enum TurnUpdate<'a> {
    /// Record the effective input, identical to the original in 0.3.0.
    Prepare,
    StartStreaming {
        request_id: &'a str,
    },
    /// One coalesced batch of assistant text.
    Delta(&'a str),
    /// Submit only after the adapter reports Done. Flush all text batches first.
    Complete {
        request_id: &'a str,
        finish_reason: &'a str,
        usage: Option<&'a model_provider::generation::Usage>,
    },
    Fail {
        code: &'a str,
    },
    Cancel,
    Interrupt,
}

#[derive(serde::Serialize)]
pub(super) struct StateEvent<'a> {
    pub state: &'a str,
    pub cause: Option<&'a str>,
}

#[derive(serde::Serialize)]
pub(super) struct FinalMessage<'a> {
    pub text: &'a str,
    pub finish_reason: &'a str,
    pub truncated: bool,
}

#[derive(serde::Serialize)]
pub(super) struct FailureEvent<'a> {
    pub code: &'a str,
}
