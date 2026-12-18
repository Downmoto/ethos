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
    request::Purpose,
    session::SessionId,
    turn::{TurnAdmission, TurnId, TurnUpdate},
    worker::WorkspaceCell,
};
use model_provider::generation::{FunctionCall, Message};

/// Reserved for an authorised tool result in a later milestone.
pub struct ToolResult {
    pub call_id: String,
    pub content: String,
}
use std::sync::Arc;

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
        let Self { turn, original } = self;
        let result = stages.pre_context(original);
        let session = turn.session;
        let id = turn.id;
        let effective = turn
            .workspace
            .run(move |owner| {
                let prepared = result.and_then(|text| {
                    owner.update_turn(session, id, TurnUpdate::Prepare(&text))?;
                    Ok(text)
                });
                if let Err(error) = &prepared {
                    owner.update_turn(
                        session,
                        id,
                        TurnUpdate::Fail {
                            code: error.code.as_str(),
                        },
                    )?;
                }
                prepared
            })
            .await?;
        Ok(PreparingTurn { turn, effective })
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
