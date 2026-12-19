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
pub enum TurnAdmission<T = TurnId> {
    Created(T),
    Replay(TurnId),
}

#[derive(serde::Serialize)]
pub(super) struct TextEvent<'a> {
    pub text: &'a str,
}

/// Maximum UTF-8 bytes in one persisted text or reasoning batch.
pub const MAX_DELTA_BYTES: usize = 64 * 1024;

/// A single durable operation on the session's active turn.
#[derive(Debug)]
pub enum TurnUpdate<'a> {
    /// Record the effective input after the pre-context stage.
    Prepare(&'a str),
    StartStreaming {
        request_id: &'a str,
    },
    /// Estimated tokens in provider output before middleware, including reasoning.
    Output {
        text: &'a str,
        reasoning: bool,
        output_tokens_estimate: u64,
    },
    /// Submit only after the adapter reports Done. Flush all text batches first.
    Complete(super::request::RequestCompletion<'a>),
    /// Fail before dispatch only if the expected pending attempt still matches.
    FailPreparation {
        request_id: Option<&'a str>,
        code: &'a str,
    },
    /// Record provider accounting when a terminal response is rejected.
    RejectResponse {
        code: &'a str,
        result: super::request::RequestCompletion<'a>,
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

/// State used for conversation selection. Only a preparing turn is active here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryState {
    Active,
    Completed,
    Interrupted,
    Failed,
    Overflow,
    Cancelled,
}

/// Conversation events used for selection and the omission trace.
pub struct HistoryEvent {
    pub turn: TurnId,
    pub state: HistoryState,
    pub sequence: u64,
    pub content: HistoryContent,
}

pub enum HistoryContent {
    Effective(String),
    Final(String),
    Interrupted,
    /// Trace-only sources retain the decoded byte length in place of their text.
    Omitted(HistoryKind, u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryKind {
    Original,
    Delta,
    Reasoning,
    Effective,
    Final,
}

/// Durable turn projection. Output remains partial until completion.
#[derive(Debug, serde::Serialize)]
pub struct TurnStatus {
    pub state: String,
    pub created_at: String,
    pub updated_at: String,
    pub terminal_cause: Option<String>,
    pub output: String,
    pub finish_reason: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

impl TurnStatus {
    pub fn terminal(&self) -> bool {
        terminal(&self.state)
    }
}

pub(super) fn terminal(state: &str) -> bool {
    matches!(state, "completed" | "cancelled" | "failed" | "interrupted")
}

#[derive(Debug, serde::Serialize)]
pub struct TurnEvent {
    pub sequence: u64,
    pub kind: String,
    pub payload: serde_json::Value,
}

pub struct EventPage {
    pub events: std::collections::VecDeque<TurnEvent>,
    pub terminal: bool,
    pub full: bool,
}

/// Historical request decisions without the assembled or outbound prompt.
#[derive(Debug, serde::Serialize)]
pub struct TurnContext {
    pub agent_id: String,
    pub snapshot_revision: String,
    pub current_revision: Option<String>,
    pub requests: Vec<RequestContext>,
    pub summaries: Vec<SummaryLineage>,
}

#[derive(Debug, serde::Serialize)]
pub struct RequestContext {
    pub request_id: String,
    pub purpose: String,
    pub state: String,
    pub provider_id: String,
    pub model_name: String,
    pub sources: serde_json::Value,
    pub budget: serde_json::Value,
    pub input_tokens_estimate: Option<u64>,
    pub output_tokens_estimate: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub reasoning_output_tokens: Option<u64>,
}

#[derive(Debug, serde::Serialize)]
pub struct SummaryLineage {
    pub request_id: String,
    pub first_sequence: u64,
    pub last_sequence: u64,
    pub source_ids: serde_json::Value,
    pub parents: serde_json::Value,
    pub prompt_revision: String,
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub provider_id: String,
    pub model_name: String,
    pub created_at: String,
}
