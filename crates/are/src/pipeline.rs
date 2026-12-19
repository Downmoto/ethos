//! Admission and ordered, in-process turn processing.

mod assembly;
mod execution;
mod outbound;
mod summary;
pub use assembly::{Assembly, Generation};
pub use execution::ExecutionError;
pub use outbound::PreparedCall;

use crate::PreparedAgent;
use ethos_core::Error;
use ethos_domain::workspace::{
    request::{Purpose, RequestCompletion, Usage},
    session::SessionId,
    turn::{TurnAdmission, TurnId, TurnUpdate},
    worker::WorkspaceCell,
};
use model_provider::generation::{FunctionCall, Message};
use std::sync::Arc;

/// Reserved for an authorised tool result in a later milestone.
pub struct ToolResult {
    pub call_id: String,
    pub content: String,
}

/// In-process stages run outside the workspace worker.
pub trait Middleware: Send + Sync {
    fn pre_context(&self, input: String) -> Result<String, Error> {
        Ok(input)
    }

    /// Transform message content before the runtime checks policy and budget.
    fn pre_provider(&self, _purpose: Purpose, _messages: &mut [Message]) -> Result<(), Error> {
        Ok(())
    }

    /// Reserved for capability-enabled turns. These hooks grant no authority.
    fn tool_request(&self, _call: &mut FunctionCall) -> Result<(), Error> {
        Ok(())
    }
    fn tool_result(&self, _result: &mut ToolResult) -> Result<(), Error> {
        Ok(())
    }

    /// Process visible provider text before storing a delta.
    fn output(&self, text: String) -> Result<String, Error> {
        Ok(text)
    }
}

/// Runs stages in registration order, passing each result to the next stage.
/// An empty chain preserves the input. The first error stops processing.
#[derive(Default)]
pub struct MiddlewareChain {
    stages: Vec<Box<dyn Middleware>>,
}

impl MiddlewareChain {
    pub fn push(&mut self, stage: impl Middleware + 'static) {
        self.stages.push(Box::new(stage));
    }
}

impl Middleware for MiddlewareChain {
    fn pre_context(&self, input: String) -> Result<String, Error> {
        self.stages
            .iter()
            .try_fold(input, |text, stage| stage.pre_context(text))
    }

    fn pre_provider(&self, purpose: Purpose, messages: &mut [Message]) -> Result<(), Error> {
        self.stages
            .iter()
            .try_for_each(|stage| stage.pre_provider(purpose, messages))
    }

    fn tool_request(&self, call: &mut FunctionCall) -> Result<(), Error> {
        self.stages.iter().try_for_each(|s| s.tool_request(call))
    }

    fn tool_result(&self, result: &mut ToolResult) -> Result<(), Error> {
        self.stages.iter().try_for_each(|s| s.tool_result(result))
    }

    fn output(&self, text: String) -> Result<String, Error> {
        self.stages
            .iter()
            .try_fold(text, |text, stage| stage.output(text))
    }
}

/// A newly admitted turn. Only this step has access to the original input.
#[must_use = "a newly admitted turn needs an execution owner"]
pub struct QueuedTurn {
    turn: ActiveTurn,
    original: String,
}

/// The captured agent and workspace remain paired throughout execution.
struct ActiveTurn {
    workspace: Arc<WorkspaceCell>,
    session: SessionId,
    id: TurnId,
    agent: PreparedAgent,
}

/// The effective input has been committed and can be used for context budgeting.
pub struct PreparingTurn {
    turn: ActiveTurn,
    effective: String,
}

impl PreparedAgent {
    /// Return the existing ID on replay without handing out another executor.
    pub async fn admit(
        self,
        workspace: Arc<WorkspaceCell>,
        session: SessionId,
        key: String,
        original: String,
    ) -> Result<TurnAdmission<QueuedTurn>, Error> {
        let (admission, agent, original) = workspace
            .run(move |owner| {
                let admission =
                    owner.admit_turn(session, &key, &original, &self.definition, &self.provider)?;
                Ok((admission, self, original))
            })
            .await?;
        Ok(match admission {
            TurnAdmission::Replay(id) => TurnAdmission::Replay(id),
            TurnAdmission::Created(id) => TurnAdmission::Created(QueuedTurn {
                turn: ActiveTurn {
                    workspace,
                    session,
                    id,
                    agent,
                },
                original,
            }),
        })
    }
}

impl QueuedTurn {
    pub fn id(&self) -> TurnId {
        self.turn.id
    }

    /// Commit either the effective text or a terminal failure. Stage diagnostics
    /// may contain original input, so only the stable error code is recorded.
    pub async fn prepare(self, stages: &dyn Middleware) -> Result<PreparingTurn, Error> {
        self.prepare_tracked(stages)
            .await
            .map_err(StageError::into_error)
    }

    pub(crate) async fn prepare_tracked(
        self,
        stages: &dyn Middleware,
    ) -> Result<PreparingTurn, StageError<Error>> {
        let Self { turn, original } = self;
        let session = turn.session;
        let id = turn.id;
        let result = match stages.pre_context(original) {
            Ok(text) => {
                turn.workspace
                    .run_admitted(move |owner| {
                        owner.update_turn(session, id, TurnUpdate::Prepare(&text))?;
                        Ok(text)
                    })
                    .await
            }
            Err(error) => Err(error),
        };
        let effective = match result {
            Ok(text) => text,
            Err(error) => return Err(turn.fail(error.code.as_str(), Failure::Turn, error).await),
        };
        Ok(PreparingTurn { turn, effective })
    }
}

/// A failed stage can release admission only after a durable terminal transition.
pub(crate) enum StageError<E> {
    Recorded(E),
    Unresolved(Error),
}

impl<E: From<Error>> StageError<E> {
    pub(crate) fn outcome(self) -> Result<(), Error> {
        match self {
            Self::Recorded(_) => Ok(()),
            Self::Unresolved(error) => Err(error),
        }
    }

    fn into_error(self) -> E {
        match self {
            Self::Recorded(error) => error,
            Self::Unresolved(error) => error.into(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Attempt {
    pub id: String,
    finish: Option<String>,
    usage: Option<Usage>,
    output_tokens: u64,
}

impl Attempt {
    pub fn completion(&self) -> Option<RequestCompletion<'_>> {
        Some(RequestCompletion {
            request_id: &self.id,
            finish_reason: self.finish.as_deref().filter(|s| !s.trim().is_empty())?,
            usage: self.usage.as_ref(),
            output_tokens_estimate: Some(self.output_tokens),
        })
    }
}

enum Failure {
    Turn,
    Preparing(Option<Attempt>),
    Generation(Attempt),
    Claim(String),
}

impl ActiveTurn {
    async fn fail<E>(&self, code: &'static str, failure: Failure, error: E) -> StageError<E> {
        let session = self.session;
        let id = self.id;
        let result = self
            .workspace
            .run_admitted(move |owner| {
                let update = match &failure {
                    Failure::Turn => TurnUpdate::Fail { code },
                    Failure::Generation(attempt) => match attempt.completion() {
                        Some(result) => TurnUpdate::RejectResponse { code, result },
                        None => TurnUpdate::Fail { code },
                    },
                    Failure::Claim(request) => TurnUpdate::FailPreparation {
                        code,
                        request_id: Some(request),
                    },
                    Failure::Preparing(pending) => {
                        match pending.as_ref().and_then(|p| p.completion()) {
                            Some(result) => TurnUpdate::RejectResponse { code, result },
                            None => TurnUpdate::FailPreparation {
                                code,
                                request_id: pending.as_ref().map(|p| p.id.as_str()),
                            },
                        }
                    }
                };
                // Cancellation can win while this operation waits for the worker.
                if let Err(write_error) = owner.update_turn(session, id, update)
                    && !owner.turn_terminal(session, id)?
                {
                    return Err(write_error);
                }
                Ok(())
            })
            .await;
        match result {
            Ok(()) => StageError::Recorded(error),
            Err(write_error) => StageError::Unresolved(write_error),
        }
    }
}

impl PreparingTurn {
    pub fn id(&self) -> TurnId {
        self.turn.id
    }

    pub(crate) fn agent_mut(&mut self) -> &mut PreparedAgent {
        &mut self.turn.agent
    }

    pub fn agent(&self) -> &PreparedAgent {
        &self.turn.agent
    }

    pub fn effective_input(&self) -> &str {
        &self.effective
    }
}
