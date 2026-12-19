//! Built-in chat request encoding, transport, and streamed events.

mod ollama;
mod sse;
mod stream;

pub use stream::Generation;

use super::{
    GenerationProtocol,
    GenerationProtocol::{ChatCompletions, OllamaChat},
    Provider,
};
use crate::{
    Error, ErrorCode,
    generation::{Message, ModelRequest},
};
use reqwest::{
    Response, StatusCode,
    header::{ACCEPT, CONTENT_TYPE},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

const MAX_ERROR_BYTES: usize = 16 * 1024;

/// Request-time facts used to evaluate catalogue prices against eventual usage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PricingQualifiers {
    pub service_tier: String,
    pub region: Option<String>,
    pub batch: bool,
}

/// A request encoded without network access. Its exact body can be stored
/// before dispatch, and the credential is supplied separately.
pub struct PreparedGeneration {
    provider: Provider,
    protocol: GenerationProtocol,
    model: String,
    pricing: PricingQualifiers,
    endpoint: Url,
    body: Vec<u8>,
}

impl Provider {
    fn pricing_qualifiers(&self) -> PricingQualifiers {
        // Both streaming adapters use the default tier and send individual requests.
        // A proxy connection cannot establish the upstream processing region.
        let region = match self {
            Self::OpenAi(settings)
                if settings.base_url.trim_end_matches('/')
                    == super::OpenAiProvider::DEFAULT_BASE_URL =>
            {
                Some("global".into())
            }
            Self::OpenAi(_) | Self::Ollama(_) => None,
        };
        PricingQualifiers {
            service_tier: "default".into(),
            region,
            batch: false,
        }
    }

    pub fn prepare_generation(&self, request: &ModelRequest) -> Result<PreparedGeneration, Error> {
        self.generation_protocol().prepare(self, request)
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

impl GenerationProtocol {
    fn prepare(
        self,
        provider: &Provider,
        request: &ModelRequest,
    ) -> Result<PreparedGeneration, Error> {
        provider.validate()?;
        let mut endpoint = provider.url()?;
        match self {
            ChatCompletions => {
                endpoint
                    .path_segments_mut()
                    .map_err(|_| {
                        Error::new(ErrorCode::InvalidConfig, "invalid provider endpoint path")
                    })?
                    .pop_if_empty()
                    .extend(["chat", "completions"]);
            }
            OllamaChat => endpoint = super::ollama::api_endpoint(&endpoint, "chat"),
        }
        provider.validate_origin(&endpoint)?;

        Ok(PreparedGeneration {
            provider: provider.clone(),
            protocol: self,
            model: request.model.clone(),
            pricing: provider.pricing_qualifiers(),
            endpoint,
            body: encode(request, self)?,
        })
    }
}

impl PreparedGeneration {
    /// Connection captured when encoding this request, without credentials.
    pub fn provider(&self) -> &Provider {
        &self.provider
    }

    pub fn protocol(&self) -> GenerationProtocol {
        self.protocol
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn pricing_qualifiers(&self) -> &PricingQualifiers {
        &self.pricing
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// Sends once using the captured connection and a separately supplied key.
    pub async fn send(self, credential: Option<&[u8]>) -> Result<Generation, Error> {
        let client = self.provider.http_client()?;
        self.provider.validate_origin(&self.endpoint)?;
        let media_type = match self.protocol {
            ChatCompletions => "text/event-stream",
            OllamaChat => "application/x-ndjson",
        };
        let mut request = client
            .post(self.endpoint)
            .header(ACCEPT, media_type)
            .header(CONTENT_TYPE, "application/json")
            .body(self.body);
        if let Some(token) = self
            .provider
            .generation_credential()
            .bearer(credential, ErrorCode::Authentication)?
        {
            request = request.bearer_auth(token);
        }

        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                failure(ErrorCode::Timeout)
            } else {
                failure(ErrorCode::Unavailable)
            }
        })?;
        if response.status() != StatusCode::OK {
            return Err(response_error(response, self.protocol).await);
        }
        let event_stream = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case(media_type));
        if !event_stream {
            return Err(malformed());
        }
        Ok(Generation::new(response, self.protocol))
    }
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidRequest, message)
}

fn encode(request: &ModelRequest, protocol: GenerationProtocol) -> Result<Vec<u8>, Error> {
    if request.model.trim().is_empty() || request.messages.is_empty() {
        return Err(invalid("model generation requires a model and messages"));
    }
    if request.temperature.is_some_and(|value| {
        !value.is_finite() || value < 0.0 || (protocol == ChatCompletions && value > 2.0)
    }) || request
        .max_output_tokens
        .is_some_and(|tokens| tokens == 0 || protocol == OllamaChat && tokens > i32::MAX as u64)
    {
        return Err(invalid("invalid model generation options"));
    }
    let messages = request
        .messages
        .iter()
        .map(|message| encode_message(message, protocol))
        .collect::<Result<Vec<_>, _>>()?;
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": true
    });
    match protocol {
        ChatCompletions => {
            body["stream_options"] = json!({"include_usage": true});
            if let Some(temperature) = request.temperature {
                body["temperature"] = json!(temperature);
            }
            if let Some(tokens) = request.max_output_tokens {
                body["max_completion_tokens"] = json!(tokens);
            }
        }
        OllamaChat => {
            body["truncate"] = json!(false);
            body["shift"] = json!(false);
            if let Some(temperature) = request.temperature {
                body["options"]["temperature"] = json!(temperature);
            }
            if let Some(tokens) = request.max_output_tokens {
                body["options"]["num_predict"] = json!(tokens);
            }
        }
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

fn encode_message(message: &Message, protocol: GenerationProtocol) -> Result<Value, Error> {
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
            let mut message = match protocol {
                ChatCompletions => {
                    json!({"role": "assistant", "content": content})
                }
                OllamaChat => json!({
                    "role": "assistant",
                    "content": content.as_deref().unwrap_or_default()
                }),
            };
            if !tool_calls.is_empty() {
                let mut calls = Vec::with_capacity(tool_calls.len());
                for call in tool_calls {
                    if call.id.trim().is_empty() || call.name.trim().is_empty() {
                        return Err(invalid("function call requires an ID and name"));
                    }
                    let encoded = match protocol {
                        ChatCompletions => json!({
                            "id": call.id, "type": "function",
                            "function": {"name": call.name, "arguments": call.arguments}
                        }),
                        OllamaChat => {
                            let arguments = serde_json::from_str::<Value>(&call.arguments)
                                .ok()
                                .filter(Value::is_object)
                                .ok_or_else(|| {
                                    invalid("Ollama function arguments must be a JSON object")
                                })?;
                            json!({
                                "id": call.id,
                                "function": {"index": calls.len(), "name": call.name, "arguments": arguments}
                            })
                        }
                    };
                    calls.push(encoded);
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

async fn response_error(mut response: Response, protocol: GenerationProtocol) -> Error {
    let status = response.status();
    let code = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ErrorCode::Authentication,
        StatusCode::TOO_MANY_REQUESTS => ErrorCode::RateLimit,
        StatusCode::REQUEST_TIMEOUT => ErrorCode::Timeout,
        status if status.is_client_error() || protocol == OllamaChat => {
            let fallback = if status.is_client_error() {
                ErrorCode::InvalidRequest
            } else {
                ErrorCode::Unavailable
            };
            let mut body = Vec::new();
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) if chunk.len() <= MAX_ERROR_BYTES - body.len() => {
                        body.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(error) if error.is_timeout() => return failure(ErrorCode::Timeout),
                    _ => return failure(fallback),
                }
            }
            match protocol {
                ChatCompletions => serde_json::from_slice::<ErrorEnvelope>(&body)
                    .ok()
                    .and_then(|error| error.error.code())
                    .unwrap_or(fallback),
                OllamaChat => ollama::http_error(&body, status).unwrap_or(fallback),
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderId;

    #[test]
    fn only_the_default_openai_connection_assumes_global_processing() {
        for (url, region) in [
            ("https://api.openai.com/v1/", Some("global")),
            ("https://api.openai.com/v1/proxy", None),
            ("https://proxy.example.org/v1", None),
        ] {
            let provider = Provider::OpenAi(crate::provider::OpenAiProvider {
                base_url: url.into(),
                ..Default::default()
            });
            let pricing = provider.pricing_qualifiers();
            assert_eq!(pricing.region.as_deref(), region);
            assert_eq!(pricing.service_tier, "default");
            assert!(!pricing.batch);
        }
    }

    #[test]
    fn shared_protocol_preserves_provider_identity_and_connection() {
        let request = ModelRequest {
            model: "namespace/model:tag".into(),
            messages: vec![Message::User("Hello".into())],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: Some(32),
        };
        let openai = Provider::OpenAi(Default::default());
        let ollama = Provider::Ollama(Default::default());
        let remote = openai.prepare_generation(&request).unwrap();
        // Exercise the same protocol against a second connection without
        // changing the built-in Ollama mapping or sending either request.
        let local = ChatCompletions.prepare(&ollama, &request).unwrap();
        assert_eq!(remote.model(), request.model);
        assert_eq!(
            remote.pricing_qualifiers().region.as_deref(),
            Some("global")
        );
        assert_eq!(local.pricing_qualifiers().region, None);
        assert_eq!(remote.protocol(), local.protocol());
        assert_eq!(remote.body(), local.body());
        assert_eq!(remote.provider().id(), ProviderId::OpenAi);
        assert_eq!(local.provider().id(), ProviderId::Ollama);
        assert_eq!(
            remote.provider().generation_credential(),
            crate::provider::CredentialRequirement::Required
        );
        assert_eq!(
            local.provider().generation_credential(),
            crate::provider::CredentialRequirement::Optional
        );
        assert_eq!(remote.endpoint.origin(), openai.url().unwrap().origin());
        assert_eq!(local.endpoint.origin(), ollama.url().unwrap().origin());
        assert_eq!(local.endpoint.path(), "/v1/chat/completions");
        assert_eq!(ollama.generation_protocol(), OllamaChat);
    }
}
