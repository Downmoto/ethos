//! Ollama native chat frames and redacted error classification.

use super::{failure, malformed, stream::finish_reason};
use crate::{
    Error, ErrorCode,
    generation::{FunctionDelta, GenerationEvent, Usage},
};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::VecDeque;

#[derive(Deserialize)]
struct Chunk {
    message: Option<Message>,
    done: Option<bool>,
    done_reason: Option<String>,
    prompt_eval_count: Option<u64>,
    prompt_eval_cached_count: Option<u64>,
    eval_count: Option<u64>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    content: String,
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
}

#[derive(Deserialize)]
struct ToolCall {
    id: Option<String>,
    function: Function,
}

#[derive(Deserialize)]
struct Function {
    index: u32,
    name: String,
    arguments: Map<String, Value>,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
}

fn context_overflow(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "input length exceeds maximum context length",
        "prompt is longer than the context length",
        "input exceeds the maximum context length",
        "exceeds the available context size",
        "exceeds context window",
        "exceeds the context window",
        "exceeds the context length",
    ]
    .iter()
    .any(|phrase| message.contains(phrase))
}

pub(super) fn http_error(body: &[u8], status: StatusCode) -> Option<ErrorCode> {
    let message = serde_json::from_slice::<ErrorBody>(body).ok()?.error;
    if context_overflow(&message) {
        Some(ErrorCode::ContextOverflow)
    } else if status == StatusCode::NOT_FOUND {
        Some(ErrorCode::ModelNotFound)
    } else {
        None
    }
}

pub(super) fn decode(frame: &[u8], pending: &mut VecDeque<GenerationEvent>) -> Result<(), Error> {
    let chunk: Chunk = serde_json::from_slice(frame).map_err(|_| malformed())?;
    if let Some(error) = chunk.error {
        return Err(failure(if context_overflow(&error) {
            ErrorCode::ContextOverflow
        } else {
            ErrorCode::Unavailable
        }));
    }
    let message = chunk.message.ok_or_else(malformed)?;
    let done = chunk.done.ok_or_else(malformed)?;
    let finish = match (done, chunk.done_reason) {
        (true, Some(reason)) => Some(finish_reason(reason)?),
        (false, None) => None,
        _ => return Err(malformed()),
    };
    if let Some(thinking) = message.thinking.filter(|thinking| !thinking.is_empty()) {
        pending.push_back(GenerationEvent::Reasoning(thinking));
    }
    if !message.content.is_empty() {
        pending.push_back(GenerationEvent::Text(message.content));
    }
    for call in message.tool_calls {
        pending.push_back(GenerationEvent::ToolCall(FunctionDelta {
            index: call.function.index,
            id: call.id,
            name: Some(call.function.name),
            arguments: Some(Value::Object(call.function.arguments).to_string()),
        }));
    }
    if let Some(finish) = finish {
        pending.push_back(GenerationEvent::Finish(finish));
        if let (Some(input_tokens), Some(output_tokens)) =
            (chunk.prompt_eval_count, chunk.eval_count)
        {
            pending.push_back(GenerationEvent::Usage(Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens: chunk.prompt_eval_cached_count,
                reasoning_output_tokens: None,
            }));
        }
        pending.push_back(GenerationEvent::Done);
    }
    Ok(())
}
