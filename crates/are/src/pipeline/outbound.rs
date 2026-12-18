//! Validate, transform and record the exact provider bytes before dispatch.

use super::{Assembly, Generation, Middleware, PreparingTurn, StageError};
use context::Instruction;
use ethos_core::{Error, ErrorCode};
use ethos_domain::workspace::request::{Purpose, RequestSnapshot};
use model_provider::{
    generation::{Message, ModelRequest},
    provider::PreparedGeneration,
};

/// The provider body and its durable attempt ID travel together.
#[must_use = "the recorded attempt must be completed or closed"]
pub struct PreparedCall<'a> {
    pub(super) turn: &'a PreparingTurn,
    pub(super) stages: &'a dyn Middleware,
    pub(super) request_id: String,
    pub(super) generation: PreparedGeneration,
}

impl PreparedCall<'_> {
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    pub fn body(&self) -> &[u8] {
        self.generation.body()
    }
}

impl PreparingTurn {
    /// Compact older history as needed, rebuilding from the committed snapshot
    /// after every summary. Every attempt passes through the same policy check.
    pub async fn prepare_generation<'a>(
        &'a self,
        system: Option<Instruction<'_>>,
        security: Instruction<'_>,
        stages: &'a dyn Middleware,
        mut authorise: impl FnMut(&ModelRequest) -> Result<(), Error>,
    ) -> Result<PreparedCall<'a>, Error> {
        loop {
            if let Some(call) = self
                .prepare_next(system, security, stages, &mut authorise)
                .await
                .map_err(StageError::into_error)?
            {
                return Ok(call);
            }
        }
    }

    /// None means a summary was committed. Refresh request inputs before rebuilding.
    pub(crate) async fn prepare_next<'a>(
        &'a self,
        system: Option<Instruction<'_>>,
        security: Instruction<'_>,
        stages: &'a dyn Middleware,
        mut authorise: impl FnMut(&ModelRequest) -> Result<(), Error>,
    ) -> Result<Option<PreparedCall<'a>>, StageError<Error>> {
        let mut pending = None;
        let result = self
            .build(system, security, async |request| {
                self.summarise(request, stages, &mut authorise, &mut pending)
                    .await
            })
            .await;
        if let Assembly::Ready(plan) = self.fail_on_error(result, pending).await? {
            let result = self
                .record_call(Purpose::Generation, *plan, stages, authorise)
                .await;
            return self.fail_on_error(result, None).await.map(Some);
        }
        Ok(None)
    }

    pub(super) async fn record_call<'a>(
        &'a self,
        purpose: Purpose,
        mut plan: Generation,
        stages: &'a dyn Middleware,
        authorise: impl FnOnce(&ModelRequest) -> Result<(), Error>,
    ) -> Result<PreparedCall<'a>, Error> {
        let agent = self.agent();
        let encode = |request: &ModelRequest| {
            agent
                .provider
                .prepare_generation(request)
                .map_err(|e| Error::new(ErrorCode::InvalidRequest, e.message))
        };
        let assembly = encode(&plan.request)?;
        let roles = plan
            .request
            .messages
            .iter()
            .map(Role::of)
            .collect::<Result<Vec<_>, _>>()?;
        let original = text_estimate(&plan)?;
        if original != plan.input_tokens {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "context estimate differs from assembled messages",
            ));
        }
        stages.pre_provider(purpose, &mut plan.request.messages)?;
        // The summary task has system authority even on providers that need a user suffix.
        if matches!(purpose, Purpose::Summary)
            && !matches!(plan.request.messages.last(), Some(Message::User(text)) if text == super::summary::SUMMARY_TASK)
        {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "middleware changed the summary task",
            ));
        }
        for (message, role) in plan.request.messages.iter().zip(roles) {
            if Role::of(message)? != role {
                return Err(Error::new(
                    ErrorCode::InvalidRequest,
                    "middleware changed a role or instruction",
                ));
            }
        }
        let estimate = text_estimate(&plan)?;
        let generation = encode(&plan.request)?;
        authorise(&plan.request)?;

        let session = self.turn.session;
        let turn = self.id();
        let metadata = agent.metadata.clone();
        let mut budget = serde_json::to_value(&plan.budget)
            .map_err(|_| Error::new(ErrorCode::InvalidConfig, "cannot encode request budget"))?;
        budget["effective_output_tokens"] = serde_json::json!(plan.request.max_output_tokens);
        let (request_id, generation) = self
            .turn
            .workspace
            .run_admitted(move |owner| {
                let request_id = owner.prepare_request(
                    session,
                    turn,
                    RequestSnapshot {
                        purpose,
                        assembly: Some(&assembly),
                        generation: &generation,
                        sources: &plan.sources,
                        budget: &budget,
                        input_tokens_estimate: estimate,
                        metadata: &metadata,
                    },
                )?;
                Ok((request_id, generation))
            })
            .await?;
        Ok(PreparedCall {
            turn: self,
            stages,
            request_id,
            generation,
        })
    }
}

#[derive(PartialEq)]
enum Role {
    Instruction(String),
    User,
    Assistant,
}

impl Role {
    fn of(message: &Message) -> Result<Self, Error> {
        match message {
            Message::System(text) => Ok(Self::Instruction(text.clone())),
            Message::User(_) => Ok(Self::User),
            Message::Assistant {
                content: Some(_),
                tool_calls,
            } if tool_calls.is_empty() => Ok(Self::Assistant),
            _ => Err(Error::new(
                ErrorCode::InvalidRequest,
                "tool messages are unsupported for this agent",
            )),
        }
    }
}

fn text_estimate(plan: &Generation) -> Result<u64, Error> {
    plan.budget
        .check_input(plan.request.messages.iter().map(|message| match message {
            Message::System(text)
            | Message::User(text)
            | Message::Assistant {
                content: Some(text),
                ..
            } => text.as_str(),
            _ => unreachable!("validated text messages"),
        }))
}
