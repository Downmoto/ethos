//! Model input and streamed output shared by the built-in providers.

use serde_json::Value;

/// One request for a text completion. The provider adapter owns wire encoding.
pub struct ModelRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub temperature: Option<f64>,
    pub max_output_tokens: Option<u64>,
    pub tools: Vec<FunctionTool>,
}

pub enum Message {
    System(String),
    User(String),
    Assistant {
        content: Option<String>,
        tool_calls: Vec<FunctionCall>,
    },
    Tool {
        call_id: String,
        content: String,
    },
}

pub struct FunctionTool {
    pub name: String,
    pub description: Option<String>,
    pub parameters: Value,
}

pub struct FunctionCall {
    pub id: String,
    pub name: String,
    /// The original JSON argument text supplied by the model.
    pub arguments: String,
}

/// Parts of a model-produced function call. Group by index and keep the
/// argument fragments in arrival order, including when calls are interleaved.
#[derive(Debug, PartialEq, Eq)]
pub struct FunctionDelta {
    pub index: u32,
    pub id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
    Other(String),
}

impl FinishReason {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::ToolCalls => "tool_calls",
            Self::ContentFilter => "content_filter",
            Self::Other(reason) => reason,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: Option<u64>,
    pub reasoning_output_tokens: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum GenerationEvent {
    Text(String),
    Refusal(String),
    /// Provider thinking for inspection, separate from assistant text.
    Reasoning(String),
    ToolCall(FunctionDelta),
    Finish(FinishReason),
    Usage(Usage),
    /// The provider's terminal marker was observed after its finish reason.
    Done,
}
