//! Workspace-local turn identity and admission results.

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
pub(super) struct OriginalInput<'a> {
    pub text: &'a str,
}
