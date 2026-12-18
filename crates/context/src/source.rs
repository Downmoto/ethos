//! Borrowed inputs for one context build. The caller retains the durable history.

use crate::PlanError;
use ethos_domain::workspace::{WorkspaceId, project::ProjectId, session::SessionId, turn::TurnId};
use serde::{Serialize, Serializer};

fn display_id<S: Serializer>(
    id: &impl std::fmt::Display,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(id)
}

pub(crate) fn optional_turn<S: Serializer>(
    turn: &Option<TurnId>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match turn {
        Some(id) => serializer.collect_str(id),
        None => serializer.serialize_none(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Scope {
    #[serde(serialize_with = "display_id")]
    pub workspace: WorkspaceId,
    #[serde(serialize_with = "display_id")]
    pub project: ProjectId,
    #[serde(serialize_with = "display_id")]
    pub session: SessionId,
}

#[derive(Clone, Copy, Debug)]
pub struct Instruction<'a> {
    pub id: &'a str,
    pub revision: &'a str,
    pub text: &'a str,
}

#[derive(Clone, Copy, Debug)]
pub struct AgentSnapshot<'a> {
    pub id: &'a str,
    pub revision: &'a str,
    pub instructions: Option<&'a str>,
    pub capabilities: &'a [&'a str],
}

#[derive(Clone, Copy, Debug)]
pub struct ToolReceipt<'a> {
    pub tool: &'a str,
    pub call_id: &'a str,
    pub success: bool,
    pub outcome: &'a str,
    pub effect: &'a str,
    pub references: &'a [&'a str],
    pub events: &'a [u64],
}

/// Only a successfully completed model request can consume a tool result.
/// Receipt eligibility is derived from this state and the completed turn count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolState<'a> {
    Requested,
    Executed,
    Consumed { request_id: &'a str },
}

/// Keep the call and its result atomic throughout selection.
#[derive(Clone, Copy, Debug)]
pub struct Exchange<'a> {
    pub(crate) tool: &'a str,
    pub(crate) call_id: &'a str,
    pub(crate) arguments: &'a str,
    result: Option<&'a str>,
    state: ToolState<'a>,
    pub(crate) receipt: Option<ToolReceipt<'a>>,
}

impl<'a> Exchange<'a> {
    pub fn new(
        tool: &'a str,
        call_id: &'a str,
        arguments: &'a str,
        result: Option<&'a str>,
    ) -> Result<Self, PlanError> {
        if tool.trim().is_empty() || call_id.trim().is_empty() {
            return Err(PlanError::InvalidHistory);
        }
        Ok(Self {
            tool,
            call_id,
            arguments,
            result,
            state: if result.is_some() {
                ToolState::Executed
            } else {
                ToolState::Requested
            },
            receipt: None,
        })
    }

    pub fn consumed_by(mut self, request_id: &'a str) -> Result<Self, PlanError> {
        if self.state != ToolState::Executed || request_id.trim().is_empty() {
            return Err(PlanError::InvalidHistory);
        }
        self.state = ToolState::Consumed { request_id };
        Ok(self)
    }

    pub fn state(&self) -> ToolState<'a> {
        self.state
    }

    /// An untrusted projection leaves the original exchange intact.
    pub fn with_receipt(mut self, receipt: ToolReceipt<'a>) -> Self {
        if self.result.is_some()
            && receipt.tool == self.tool
            && receipt.call_id == self.call_id
            && !receipt.outcome.trim().is_empty()
            && receipt.events.len() >= 2
        {
            self.receipt = Some(receipt);
        }
        self
    }

    pub fn tool(&self) -> &'a str {
        self.tool
    }
    pub fn call_id(&self) -> &'a str {
        self.call_id
    }
    pub fn arguments(&self) -> &'a str {
        self.arguments
    }
    pub fn result(&self) -> Option<&'a str> {
        self.result
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Event<'a> {
    Omitted(HistoryKind, u64),
    Original(&'a str),
    Effective(&'a str),
    Delta(&'a str),
    Final(&'a str),
    Reasoning(&'a str),
    Instruction(&'a str),
    Tool(Exchange<'a>),
    Interrupted,
}

#[derive(Clone, Copy, Debug)]
pub struct Record<'a, T> {
    pub scope: Scope,
    pub id: &'a str,
    pub revision: &'a str,
    pub events: &'a [u64],
    pub value: T,
}

pub use ethos_domain::workspace::turn::{HistoryKind, HistoryState as State};

/// Chronological session snapshot, including the current turn last.
pub struct Turn<'a> {
    pub id: TurnId,
    pub state: State,
    pub events: &'a [Record<'a, Event<'a>>],
}

pub struct Summary<'a> {
    pub source: Record<'a, &'a str>,
    pub first_turn: TurnId,
    pub last_turn: TurnId,
    pub superseded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    System,
    Security,
    Agent,
    Capability,
    Project,
    Memory,
    Summary,
    SummaryTask,
    Original,
    Effective,
    Delta,
    Final,
    Reasoning,
    PriorInstruction,
    Interrupted,
    ActiveTool,
    CompletedTool,
    Receipt,
    ActiveChain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Authority {
    System,
    Agent,
    User,
    Assistant,
    Data,
    Provider,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Retention {
    Required,
    History,
    Optional,
    Audit,
}

#[derive(Clone, Copy, Debug)]
pub enum Content<'a> {
    Text(&'a str),
    Estimate(u64),
    Exchange(Exchange<'a>),
    Receipt(ToolReceipt<'a>),
    /// Adapter-owned replay state, never rendered as ordinary text.
    Opaque(&'a [u8]),
}

/// Revision observed at selection time. None means the source was removed.
pub struct Candidate<'a> {
    pub source: Record<'a, &'a str>,
    pub current_revision: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub struct ActiveChain<'a> {
    pub(crate) provider: &'a str,
    pub(crate) model: &'a str,
    pub(crate) turn: TurnId,
    pub(crate) source: Record<'a, &'a [u8]>,
    pub(crate) tokens: u64,
}

impl<'a> ActiveChain<'a> {
    pub fn new(
        provider: &'a str,
        model: &'a str,
        turn: TurnId,
        source: Record<'a, &'a [u8]>,
        tokens: u64,
    ) -> Result<Self, PlanError> {
        if provider.trim().is_empty()
            || model.trim().is_empty()
            || tokens == 0
            || source.value.is_empty()
        {
            return Err(PlanError::InvalidChain);
        }
        Ok(Self {
            provider,
            model,
            turn,
            source,
            tokens,
        })
    }
}

#[derive(Clone, Copy)]
pub struct ContextRequest<'a> {
    pub scope: Scope,
    pub turn: TurnId,
    pub provider: &'a str,
    pub model: &'a str,
    /// ARE input allowance after reserving output and safety space.
    pub input_budget_tokens: u64,
    pub system: Option<Instruction<'a>>,
    pub security: Instruction<'a>,
    pub agent: AgentSnapshot<'a>,
    pub capabilities: &'a [Candidate<'a>],
    pub project: &'a [Candidate<'a>],
    pub memory: &'a [Candidate<'a>],
    pub summaries: &'a [Summary<'a>],
    pub turns: &'a [Turn<'a>],
    pub chain: Option<ActiveChain<'a>>,
}

impl Turn<'_> {
    pub(crate) fn eligible(&self) -> bool {
        self.state == State::Completed
            && self.events.iter().all(|record| match record.value {
                Event::Tool(exchange) => matches!(exchange.state(), ToolState::Consumed { .. }),
                _ => true,
            })
    }
}
