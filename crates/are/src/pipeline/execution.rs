//! A single recorded generation attempt. Only a provider terminal signal can
//! promote durable output batches to a final assistant message.

use super::{ActiveTurn, Middleware, PreparedCall};
use ethos_core::Error;
use ethos_domain::workspace::{
    request::RequestCompletion,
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
        let turn = &self.turn.turn;
        let request_id = self.request_id.clone();
        let session = turn.session;
        let id = turn.id;
        turn.workspace
            .run(move |owner| {
                if let Err(error) = owner.update_turn(
                    session,
                    id,
                    TurnUpdate::StartStreaming {
                        request_id: &request_id,
                    },
                ) {
                    owner.update_turn(
                        session,
                        id,
                        TurnUpdate::FailPreparation {
                            request_id: Some(&request_id),
                            code: error.code.as_str(),
                        },
                    )?;
                    return Err(error);
                }
                Ok(())
            })
            .await?;

        let result = turn
            .stream(self.request_id, self.generation, self.stages)
            .await;
        if let Err(error) = &result {
            let code = error.code();
            turn.workspace
                .run(move |owner| owner.update_turn(session, id, TurnUpdate::Fail { code }))
                .await?;
        }
        result
    }
}

impl ActiveTurn {
    async fn stream(
        &self,
        request_id: String,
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
                        self.persist(std::mem::take(&mut output), false).await?;
                        read.await
                    }
                }
            };
            use GenerationEvent::*;
            // Preserve earlier text on transport, decoding or middleware failure.
            if !output.is_empty()
                && (Instant::now() >= deadline || !matches!(event, Ok(Some(Text(_) | Refusal(_)))))
            {
                self.persist(std::mem::take(&mut output), false).await?;
            }
            match event?.ok_or(ExecutionError::MissingTerminal)? {
                Text(text) | Refusal(text) => {
                    output_bytes = output_bytes.saturating_add(text.len() as u64);
                    let text = match stages.output(text) {
                        Ok(text) => text,
                        Err(error) => {
                            self.persist(output, false).await?;
                            return Err(error.into());
                        }
                    };
                    if output.is_empty() {
                        deadline = Instant::now() + FLUSH_INTERVAL;
                    }
                    output.push_str(&text);
                    if output.len() >= MAX_DELTA_BYTES {
                        self.persist(std::mem::take(&mut output), false).await?;
                    }
                }
                Reasoning(text) => {
                    output_bytes = output_bytes.saturating_add(text.len() as u64);
                    self.persist(text, true).await?;
                }
                ToolCall(_) | Finish(FinishReason::ToolCalls) => {
                    return Err(ExecutionError::UnsupportedToolCall);
                }
                Finish(reason) => finish = Some(reason),
                Usage(observed) => usage = Some(observed),
                Done => break,
            }
        }
        let reason = finish.ok_or(ExecutionError::MissingTerminal)?;
        let session = self.session;
        let turn = self.id;
        self.workspace
            .run(move |owner| {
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

    pub(super) async fn persist(&self, text: String, reasoning: bool) -> Result<(), Error> {
        let session = self.session;
        let turn = self.id;
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let (chunk, tail) = rest.split_at(rest.floor_char_boundary(MAX_DELTA_BYTES));
            let batch = chunk.to_owned();
            self.workspace
                .run(move |owner| {
                    let update = if reasoning {
                        TurnUpdate::Reasoning(&batch)
                    } else {
                        TurnUpdate::Delta(&batch)
                    };
                    owner.update_turn(session, turn, update)
                })
                .await?;
            rest = tail;
        }
        Ok(())
    }
}
