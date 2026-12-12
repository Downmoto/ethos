//! Chat Completions request encoding, transport, and streamed events.

mod sse;
mod stream;

pub use stream::Generation;

use super::{Provider, ProviderId};
use crate::{
    Error, ErrorCode,
    generation::{Message, ModelRequest},
};
use reqwest::{
    Response, StatusCode,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

const MAX_ERROR_BYTES: usize = 16 * 1024;

/// A request encoded without network access. Its exact body can be stored
/// before dispatch, and the credential is supplied separately.
pub struct PreparedGeneration {
    provider: Provider,
    endpoint: Url,
    body: Vec<u8>,
}

impl Provider {
    pub fn prepare_generation(&self, request: &ModelRequest) -> Result<PreparedGeneration, Error> {
        self.validate()?;
        let mut endpoint = self.url()?;
        endpoint
            .path_segments_mut()
            .map_err(|_| Error::new(ErrorCode::InvalidConfig, "invalid provider endpoint path"))?
            .pop_if_empty()
            .extend(["chat", "completions"]);
        self.validate_origin(&endpoint)?;

        Ok(PreparedGeneration {
            provider: self.clone(),
            endpoint,
            body: encode(request, self.id())?,
        })
    }

    /// Convenience for callers that do not need to store the body before sending.
    pub async fn generate(
        &self,
        request: &ModelRequest,
        credential: Option<&[u8]>,
    ) -> Result<Generation, Error> {
        self.prepare_generation(request)?.send(credential).await
    }
}

impl PreparedGeneration {
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// Sends once using the captured connection and a separately supplied key.
    pub async fn send(self, credential: Option<&[u8]>) -> Result<Generation, Error> {
        let client = self.provider.http_client()?;
        self.provider.validate_origin(&self.endpoint)?;
        let mut request = client
            .post(self.endpoint)
            .header(ACCEPT, "text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .body(self.body);
        if let Some(token) = credential {
            if token.is_empty() || !token.iter().all(|byte| byte.is_ascii_graphic()) {
                return Err(Error::new(
                    ErrorCode::Authentication,
                    "invalid provider credential",
                ));
            }
            let mut value = b"Bearer ".to_vec();
            value.extend_from_slice(token);
            let mut header = HeaderValue::from_bytes(&value).map_err(|_| {
                Error::new(ErrorCode::Authentication, "invalid provider credential")
            })?;
            header.set_sensitive(true);
            request = request.header(AUTHORIZATION, header);
        } else if self.provider.id() == ProviderId::OpenAi {
            return Err(Error::new(
                ErrorCode::Authentication,
                "OpenAI credential is required",
            ));
        }

        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                failure(ErrorCode::Timeout)
            } else {
                failure(ErrorCode::Unavailable)
            }
        })?;
        if response.status() != StatusCode::OK {
            return Err(response_error(response).await);
        }
        let event_stream = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"));
        if !event_stream {
            return Err(malformed());
        }
        Ok(Generation::new(response))
    }
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidRequest, message)
}

fn encode(request: &ModelRequest, provider: ProviderId) -> Result<Vec<u8>, Error> {
    if request.model.trim().is_empty() || request.messages.is_empty() {
        return Err(invalid("model generation requires a model and messages"));
    }
    if request.temperature.is_some_and(|value| {
        !value.is_finite() || value < 0.0 || (provider == ProviderId::OpenAi && value > 2.0)
    }) || request.max_output_tokens == Some(0)
    {
        return Err(invalid("invalid model generation options"));
    }
    let messages = request
        .messages
        .iter()
        .map(encode_message)
        .collect::<Result<Vec<_>, _>>()?;
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true}
    });
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(tokens) = request.max_output_tokens {
        let field = match provider {
            ProviderId::OpenAi => "max_completion_tokens",
            ProviderId::Ollama => "max_tokens",
        };
        body[field] = json!(tokens);
    }
    if !request.tools.is_empty() {
        let mut tools = Vec::with_capacity(request.tools.len());
        for tool in &request.tools {
            if tool.name.trim().is_empty() || !tool.parameters.is_object() {
                return Err(invalid("invalid function tool definition"));
            }
            let mut function = json!({"name": tool.name, "parameters": tool.parameters});
            if let Some(description) = &tool.description {
                function["description"] = json!(description);
            }
            tools.push(json!({"type": "function", "function": function}));
        }
        body["tools"] = json!(tools);
    }
    serde_json::to_vec(&body).map_err(|_| invalid("could not encode model generation request"))
}

fn encode_message(message: &Message) -> Result<Value, Error> {
    Ok(match message {
        Message::System(content) => json!({"role": "system", "content": content}),
        Message::User(content) => json!({"role": "user", "content": content}),
        Message::Assistant {
            content,
            tool_calls,
        } => {
            if content.is_none() && tool_calls.is_empty() {
                return Err(invalid("assistant message requires text or function calls"));
            }
            let mut message = json!({"role": "assistant", "content": content});
            if !tool_calls.is_empty() {
                let mut calls = Vec::with_capacity(tool_calls.len());
                for call in tool_calls {
                    if call.id.trim().is_empty() || call.name.trim().is_empty() {
                        return Err(invalid("function call requires an ID and name"));
                    }
                    calls.push(json!({
                        "id": call.id,
                        "type": "function",
                        "function": {"name": call.name, "arguments": call.arguments}
                    }));
                }
                message["tool_calls"] = json!(calls);
            }
            message
        }
        Message::Tool { call_id, content } => {
            if call_id.trim().is_empty() {
                return Err(invalid("function result requires a call ID"));
            }
            json!({"role": "tool", "tool_call_id": call_id, "content": content})
        }
    })
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: WireError,
}

#[derive(Deserialize)]
struct WireError {
    code: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

impl WireError {
    fn code(&self) -> Option<ErrorCode> {
        match (self.code.as_deref(), self.kind.as_deref()) {
            (Some("context_length_exceeded"), _) => Some(ErrorCode::ContextOverflow),
            (Some("model_not_found"), _) | (_, Some("not_found_error")) => {
                Some(ErrorCode::ModelNotFound)
            }
            (Some("invalid_api_key"), _) | (_, Some("authentication_error")) => {
                Some(ErrorCode::Authentication)
            }
            (Some("rate_limit_exceeded"), _) | (_, Some("rate_limit_error")) => {
                Some(ErrorCode::RateLimit)
            }
            (_, Some("invalid_request_error")) => Some(ErrorCode::InvalidRequest),
            _ => None,
        }
    }
}

async fn response_error(mut response: Response) -> Error {
    let status = response.status();
    let code = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ErrorCode::Authentication,
        StatusCode::TOO_MANY_REQUESTS => ErrorCode::RateLimit,
        StatusCode::REQUEST_TIMEOUT => ErrorCode::Timeout,
        status if status.is_client_error() => {
            let mut body = Vec::new();
            while let Ok(Some(chunk)) = response.chunk().await {
                if chunk.len() > MAX_ERROR_BYTES - body.len() {
                    return failure(ErrorCode::InvalidRequest);
                }
                body.extend_from_slice(&chunk);
            }
            serde_json::from_slice::<ErrorEnvelope>(&body)
                .ok()
                .and_then(|error| error.error.code())
                .unwrap_or(ErrorCode::InvalidRequest)
        }
        _ => ErrorCode::Unavailable,
    };
    failure(code)
}

pub(super) fn malformed() -> Error {
    failure(ErrorCode::MalformedStream)
}

fn failure(code: ErrorCode) -> Error {
    let message = match code {
        ErrorCode::Authentication => "provider rejected authentication",
        ErrorCode::RateLimit => "provider rate limit reached",
        ErrorCode::Timeout => "provider generation timed out",
        ErrorCode::InvalidRequest => "provider rejected the generation request",
        ErrorCode::ContextOverflow => "provider context window exceeded",
        ErrorCode::ModelNotFound => "model unavailable at the selected provider",
        ErrorCode::MalformedStream => "provider returned an invalid generation stream",
        ErrorCode::Interrupted => "provider stream ended before completion",
        _ => "provider generation is unavailable",
    };
    Error::new(code, message)
}
