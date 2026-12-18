//! A single recorded generation attempt. Only a provider terminal signal can
//! promote durable output batches to a final assistant message.

use super::{ActiveTurn, Attempt, Failure, Middleware, PreparedCall, StageError};
use ethos_core::Error;
use ethos_domain::workspace::{
    request::{RequestCompletion, valid_usage},
    turn::{MAX_DELTA_BYTES, TurnUpdate},
};
use model_provider::{
    generation::{FinishReason, GenerationEvent},
    provider::PreparedGeneration,
};
use tokio::time::{Duration, Instant, timeout_at};

const FLUSH_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug)]
pub enum ExecutionError {
    Provider(model_provider::Error),
    Runtime(Error),
    UnsupportedToolCall,
    MissingTerminal,
}

impl ExecutionError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Provider(error) => error.code.as_str(),
            Self::Runtime(error) => error.code.as_str(),
            Self::UnsupportedToolCall => "unsupported_tool_call",
            Self::MissingTerminal => "malformed_stream",
        }
    }
}

impl From<Error> for ExecutionError {
    fn from(error: Error) -> Self {
        Self::Runtime(error)
    }
}

impl From<model_provider::Error> for ExecutionError {
    fn from(error: model_provider::Error) -> Self {
        Self::Provider(error)
    }
}

impl PreparedCall<'_> {
    /// Claim the recorded attempt before sending its bytes exactly once.
    pub async fn execute(self) -> Result<(), ExecutionError> {
        self.execute_tracked().await.map_err(StageError::into_error)
    }

    pub(crate) async fn execute_tracked(self) -> Result<(), StageError<ExecutionError>> {
        let turn = &self.turn.turn;
        let request_id = self.request_id.clone();
        let session = turn.session;
        let id = turn.id;
        let claim = turn
            .workspace
            .run_admitted(move |owner| {
                owner.update_turn(
                    session,
                    id,
                    TurnUpdate::StartStreaming {
                        request_id: &request_id,
                    },
                )
            })
            .await;
        if let Err(error) = claim {
            return Err(turn
                .fail(
                    error.code.as_str(),
                    Failure::Claim(self.request_id),
                    error.into(),
                )
                .await);
        }
        let mut attempt = Attempt {
            id: self.request_id,
            ..Default::default()
        };
        match turn
            .stream(&mut attempt, self.generation, self.stages)
            .await
        {
            Ok(()) => Ok(()),
            Err(error) => Err(turn
                .fail(error.code(), Failure::Generation(attempt), error)
                .await),
        }
    }
}

impl ActiveTurn {
    async fn stream(
        &self,
        attempt: &mut Attempt,
        generation: PreparedGeneration,
        stages: &dyn Middleware,
    ) -> Result<(), ExecutionError> {
        let credential = self.agent.credential.as_ref().map(|key| key.as_bytes());
        let mut stream = generation.send(credential).await?;
        let mut output = String::new();
        let mut deadline = Instant::now();
        let mut finish = None;
        let mut usage = None;
        let mut output_bytes = 0u64;
        let mut unsupported = false;
        loop {
            let read = stream.next_event();
            tokio::pin!(read);
            // Keep the same read alive while flushing a slow stream.
            let event = if output.is_empty() {
                read.await
            } else {
                match timeout_at(deadline, &mut read).await {
                    Ok(event) => event,
                    Err(_) => {
                        self.persist(std::mem::take(&mut output), false, output_bytes)
                            .await?;
                        read.await
                    }
                }
            };
            use GenerationEvent::*;
            // Preserve earlier text on transport, decoding or middleware failure.
            if !output.is_empty()
                && (Instant::now() >= deadline || !matches!(event, Ok(Some(Text(_) | Refusal(_)))))
            {
                self.persist(std::mem::take(&mut output), false, output_bytes)
                    .await?;
            }
            // Drain rejected tool responses through the provider deadline for accounting.
            // No further content reaches middleware, subscribers or tool dispatch.
            if unsupported && !matches!(event, Ok(Some(_))) {
                return Err(ExecutionError::UnsupportedToolCall);
            }
            match event?.ok_or(ExecutionError::MissingTerminal)? {
                Text(text) | Refusal(text) | Reasoning(text) if unsupported => {
                    output_bytes = output_bytes.saturating_add(text.len() as u64);
                }
                Text(text) | Refusal(text) => {
                    output_bytes = output_bytes.saturating_add(text.len() as u64);
                    let text = match stages.output(text) {
                        Ok(text) => text,
                        Err(error) => {
                            self.persist(output, false, output_bytes).await?;
                            return Err(error.into());
                        }
                    };
                    if output.is_empty() {
                        deadline = Instant::now() + FLUSH_INTERVAL;
                    }
                    output.push_str(&text);
                    if output.is_empty() || output.len() >= MAX_DELTA_BYTES {
                        self.persist(std::mem::take(&mut output), false, output_bytes)
                            .await?;
                    }
                }
                Reasoning(text) => {
                    output_bytes = output_bytes.saturating_add(text.len() as u64);
                    self.persist(text, true, output_bytes).await?;
                }
                ToolCall(_) => unsupported = true,
                Finish(reason) => {
                    unsupported |= reason == FinishReason::ToolCalls;
                    finish = Some(reason);
                }
                Usage(observed) => usage = Some(observed),
                Done => break,
            }
        }
        let reason = finish.ok_or(ExecutionError::MissingTerminal)?;
        if unsupported {
            attempt.bytes = output_bytes;
            attempt.usage = usage.filter(valid_usage);
            attempt.finish = Some(reason.as_str().to_owned());
            return Err(ExecutionError::UnsupportedToolCall);
        }
        let request_id = attempt.id.clone();
        let session = self.session;
        let turn = self.id;
        self.workspace
            .run_admitted(move |owner| {
                owner.update_turn(
                    session,
                    turn,
                    TurnUpdate::Complete(RequestCompletion {
                        request_id: &request_id,
                        finish_reason: reason.as_str(),
                        usage: usage.as_ref(),
                        output_tokens_estimate: Some(output_bytes),
                    }),
                )
            })
            .await?;
        Ok(())
    }

    pub(super) async fn persist(
        &self,
        text: String,
        reasoning: bool,
        observed_bytes: u64,
    ) -> Result<(), Error> {
        let session = self.session;
        let turn = self.id;
        let mut rest = text.as_str();
        loop {
            let (chunk, tail) = rest.split_at(rest.floor_char_boundary(MAX_DELTA_BYTES));
            let batch = chunk.to_owned();
            self.workspace
                .run_admitted(move |owner| {
                    let update = TurnUpdate::Output {
                        text: &batch,
                        reasoning,
                        observed_bytes,
                    };
                    owner.update_turn(session, turn, update)
                })
                .await?;
            if tail.is_empty() {
                return Ok(());
            }
            rest = tail;
        }
    }
}
