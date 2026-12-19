//! Persistent session identity and metadata within one workspace.

use super::{WorkspaceId, agent::AgentId, project::ProjectId};
use ethos_core::{Error, ErrorCode};
use std::str::FromStr;
use uuid::Uuid;

/// Canonical UUID assigned to a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(Uuid);

impl SessionId {
    /// Allocates a new session ID.
    pub fn generate() -> Self {
        Self(Uuid::new_v4())
    }
}

impl FromStr for SessionId {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let id = Uuid::parse_str(text)
            .map_err(|_| Error::new(ErrorCode::InvalidRequest, "invalid session ID"))?;
        if id.to_string() != text {
            return Err(Error::new(ErrorCode::InvalidRequest, "invalid session ID"));
        }
        Ok(Self(id))
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Session metadata; the hidden default project remains an actual stored ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub workspace_id: WorkspaceId,
    pub id: SessionId,
    pub project_id: ProjectId,
    pub agent_id: AgentId,
    pub created_at: String,
    pub updated_at: String,
    pub revision: i64,
}

/// One bounded page of sessions ordered by immutable ID.
#[derive(Debug)]
pub struct SessionPage {
    pub items: Vec<Session>,
    pub next_cursor: Option<SessionId>,
}

/// A raw log entry, including events recorded outside a turn.
#[derive(Debug, serde::Serialize)]
pub struct SessionEvent {
    pub sequence: u64,
    pub turn_id: Option<String>,
    pub kind: String,
    pub payload: serde_json::Value,
    pub created_at: String,
}

#[derive(Debug, serde::Serialize)]
pub struct SessionEventPage {
    pub items: Vec<SessionEvent>,
    pub next_cursor: Option<u64>,
}
