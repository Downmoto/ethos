//! Read bounded provider streams and emit provider-neutral events.

use super::{GenerationProtocol, WireError, failure, malformed, ollama, sse};
use crate::{
    Error, ErrorCode,
    generation::{FinishReason, FunctionDelta, GenerationEvent, Usage},
};
use reqwest::Response;
use serde::Deserialize;
use serde_json::Value;
use std::collections::VecDeque;

/// Pull-based stream. Dropping it releases the response and stops reading.
/// The provider may already have started work and the outcome may be unknown.
pub struct Generation {
    response: Option<Response>,
    chunk: std::vec::IntoIter<u8>,
    decoder: Decoder,
    pending: VecDeque<GenerationEvent>,
    finished: bool,
    usage_seen: bool,
}

enum Decoder {
    Sse(sse::Decoder),
    Ndjson(Vec<u8>),
}

impl Generation {
    pub(super) fn new(response: Response, protocol: GenerationProtocol) -> Self {
        Self {
            response: Some(response),
            chunk: Vec::new().into_iter(),
            decoder: match protocol {
                GenerationProtocol::ChatCompletions => Decoder::Sse(sse::Decoder::default()),
                GenerationProtocol::OllamaChat => Decoder::Ndjson(Vec::new()),
            },
            pending: VecDeque::new(),
            finished: false,
            usage_seen: false,
        }
    }

    /// Returns a terminal error on early EOF or malformed input.
    /// After a terminal event or error, subsequent reads return `None`.
    pub async fn next_event(&mut self) -> Result<Option<GenerationEvent>, Error> {
        if self.response.is_none() {
            return Ok(None);
        }
        let event = self.read_event().await;
        if event.is_err() || matches!(event, Ok(GenerationEvent::Done)) {
            self.response.take();
        }
        event.map(Some)
    }

    async fn read_event(&mut self) -> Result<GenerationEvent, Error> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(event);
            }
            if let Some(byte) = self.chunk.next() {
                match &mut self.decoder {
                    Decoder::Sse(decoder) => {
                        if let Some(frame) = decoder.push(byte)? {
                            self.decode_sse(&frame)?;
                        }
                    }
                    Decoder::Ndjson(line) if byte == b'\n' => {
                        ollama::decode(line, &mut self.pending)?;
                        line.clear();
                    }
                    Decoder::Ndjson(line) => {
                        if line.len() == sse::MAX_EVENT_BYTES {
                            return Err(malformed());
                        }
                        line.push(byte);
                    }
                }
                continue;
            }
            let chunk = self
                .response
                .as_mut()
                .expect("active response")
                .chunk()
                .await
                .map_err(|error| {
                    if error.is_timeout() {
                        failure(ErrorCode::Timeout)
                    } else {
                        failure(ErrorCode::Interrupted)
                    }
                })?
                .ok_or_else(|| failure(ErrorCode::Interrupted))?;
            self.chunk = Vec::from(chunk).into_iter();
        }
    }

    fn decode_sse(&mut self, frame: &[u8]) -> Result<(), Error> {
        if frame == b"[DONE]" {
            if !self.finished {
                return Err(malformed());
            }
            self.pending.push_back(GenerationEvent::Done);
            return Ok(());
        }
        let chunk: WireChunk = serde_json::from_slice(frame).map_err(|_| malformed())?;
        if let Some(error) = chunk.error {
            return Err(failure(error.code().unwrap_or(ErrorCode::Unavailable)));
        }
        let choices = chunk.choices.ok_or_else(malformed)?;
        if choices.is_empty() {
            if self.finished
                && !self.usage_seen
                && let Some(usage) = chunk.usage
            {
                self.usage_seen = true;
                self.pending.push_back(GenerationEvent::Usage(usage.into()));
                return Ok(());
            }
            return Err(malformed());
        }
        let [choice]: [Choice; 1] = choices.try_into().map_err(|_| malformed())?;
        let delta = choice.delta;
        if self.finished
            || choice.index != 0
            || delta.audio.is_some()
            || delta.function_call.is_some()
        {
            return Err(malformed());
        }
        let finish = choice.finish_reason.map(finish_reason).transpose()?;
        self.pending.extend(
            delta
                .reasoning
                .filter(|text| !text.is_empty())
                .map(GenerationEvent::Reasoning),
        );
        self.pending.extend(
            delta
                .content
                .filter(|text| !text.is_empty())
                .map(GenerationEvent::Text),
        );
        self.pending.extend(
            delta
                .refusal
                .filter(|text| !text.is_empty())
                .map(GenerationEvent::Refusal),
        );
        self.pending.extend(
            delta
                .tool_calls
                .unwrap_or_default()
                .into_iter()
                .map(|call| {
                    let function = call.function.unwrap_or_default();
                    GenerationEvent::ToolCall(FunctionDelta {
                        index: call.index,
                        id: call.id,
                        name: function.name,
                        arguments: function.arguments,
                    })
                }),
        );
        if let Some(reason) = finish {
            self.finished = true;
            self.pending.push_back(GenerationEvent::Finish(reason));
        }
        Ok(())
    }
}

pub(super) fn finish_reason(reason: String) -> Result<FinishReason, Error> {
    Ok(match reason.as_str() {
        "stop" => FinishReason::Stop,
        "length" => FinishReason::Length,
        "tool_calls" => FinishReason::ToolCalls,
        "content_filter" => FinishReason::ContentFilter,
        "function_call" | "" => return Err(malformed()),
        _ => FinishReason::Other(reason),
    })
}

#[derive(Deserialize)]
struct WireChunk {
    choices: Option<Vec<Choice>>,
    usage: Option<WireUsage>,
    error: Option<WireError>,
}

#[derive(Deserialize)]
struct Choice {
    index: u32,
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Delta {
    reasoning: Option<String>,
    content: Option<String>,
    refusal: Option<String>,
    tool_calls: Option<Vec<WireToolCall>>,
    audio: Option<Value>,
    function_call: Option<Value>,
}

#[derive(Deserialize)]
struct WireToolCall {
    index: u32,
    id: Option<String>,
    #[serde(rename = "type")]
    _kind: Option<ToolKind>,
    function: Option<WireFunction>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ToolKind {
    Function,
}

#[derive(Default, Deserialize)]
struct WireFunction {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct WireUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    prompt_tokens_details: Option<PromptDetails>,
    completion_tokens_details: Option<CompletionDetails>,
}

#[derive(Deserialize)]
struct PromptDetails {
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct CompletionDetails {
    reasoning_tokens: Option<u64>,
}

impl From<WireUsage> for Usage {
    fn from(usage: WireUsage) -> Self {
        Self {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            cached_input_tokens: usage
                .prompt_tokens_details
                .and_then(|details| details.cached_tokens),
            reasoning_output_tokens: usage
                .completion_tokens_details
                .and_then(|details| details.reasoning_tokens),
        }
    }
}
