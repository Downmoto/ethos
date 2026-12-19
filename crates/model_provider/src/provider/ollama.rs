//! Provider-owned model discovery. None of these observations guarantees the
//! context of a future generation request with different server settings.
//!
//! Sources: <https://docs.ollama.com/api-reference/show-model-details> and
//! <https://docs.ollama.com/api/ps>.

use super::{OllamaProvider, Provider};
use crate::{Error, ErrorCode, metadata::ProviderMetadata};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::time::Duration;

const MAX_BYTES: usize = 2 * 1024 * 1024;

fn invalid() -> Error {
    Error::new(ErrorCode::InvalidMetadata, "invalid Ollama model metadata")
}

fn unavailable() -> Error {
    Error::new(
        ErrorCode::MetadataUnavailable,
        "Ollama model metadata discovery failed",
    )
}

#[derive(Deserialize)]
struct Show {
    model_info: Option<Map<String, Value>>,
    modelfile: Option<Value>,
    template: Option<Value>,
    system: Option<Value>,
    messages: Option<Value>,
    parameters: Option<String>,
    capabilities: Option<Vec<String>>,
    error: Option<Value>,
}

// The blob digest identifies the GGUF containing the verified vocabulary
// and merge order. Never open the path supplied by the server or cache it.
fn tokenizer(show: &Show) -> Option<crate::tokens::ChatTokenizer> {
    use sha2::{Digest, Sha256};
    const BLOB: &str = "sha256-3e4cb14174460404e7a233e531675303b2fbf7749c02f91864fe311ab6344e4f";
    const TEMPLATE: [u8; 32] = [
        0x2d, 0x54, 0xdb, 0x2b, 0x9b, 0xb2, 0x9c, 0xe7, 0xdb, 0x54, 0xfe, 0xa6, 0x3a, 0x89, 0x1f,
        0x58, 0x59, 0x60, 0x38, 0x13, 0xc5, 0x55, 0xb1, 0xf8, 0x8b, 0x5e, 0x09, 0x94, 0x65, 0x28,
        0x97, 0xf9,
    ];
    let info = show.model_info.as_ref()?;
    let file = show.modelfile.as_ref()?.as_str()?;
    let mut sources = file.lines().filter_map(|line| line.strip_prefix("FROM "));
    let blob = sources.next()?.rsplit(['/', '\\']).next()?;
    if blob != BLOB
        || sources.next().is_some()
        || info.get("tokenizer.ggml.pre")? != "qwen2"
        || info.get("tokenizer.ggml.model")? != "gpt2"
        || info.get("tokenizer.ggml.add_bos_token")? != false
        || show.system.is_some()
        || show.messages.is_some()
        || file.lines().any(|line| {
            line.starts_with("SYSTEM ")
                || line.starts_with("MESSAGE ")
                || line.starts_with("ADAPTER ")
        })
    {
        return None;
    }
    let hash: [u8; 32] = Sha256::digest(show.template.as_ref()?.as_str()?.as_bytes()).into();
    (hash == TEMPLATE).then_some(crate::tokens::ChatTokenizer::Qwen3Ollama)
}

fn parse_show(model: &str, bytes: &[u8]) -> Result<ProviderMetadata, Error> {
    let show: Show = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if show.error.is_some()
        || (show.model_info.is_none() && show.parameters.is_none() && show.capabilities.is_none())
    {
        return Err(invalid());
    }
    let tokenizer = tokenizer(&show);
    let mut native_context_tokens = None;
    if let Some(info) = show.model_info
        && let Some(architecture) = info.get("general.architecture")
    {
        let architecture = architecture.as_str().ok_or_else(invalid)?;
        if architecture.trim().is_empty() {
            return Err(invalid());
        }
        if let Some(context) = info.get(&format!("{architecture}.context_length")) {
            native_context_tokens = Some(context.as_u64().filter(|n| *n > 0).ok_or_else(invalid)?);
        }
    }
    let mut configured_context_tokens = None;
    if let Some(parameters) = show.parameters {
        for line in parameters.lines() {
            let mut fields = line.split_whitespace();
            if fields.next() != Some("num_ctx") {
                continue;
            }
            let context = fields
                .next()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|n| *n > 0)
                .ok_or_else(invalid)?;
            if fields.next().is_some()
                || configured_context_tokens.is_some_and(|previous| previous != context)
            {
                return Err(invalid());
            }
            configured_context_tokens = Some(context);
        }
    }
    Ok(ProviderMetadata {
        model: model.to_owned(),
        native_context_tokens,
        configured_context_tokens,
        observed_context_tokens: None,
        tokenizer,
        capabilities: show.capabilities,
    })
}

fn observed_context(model: &str, bytes: &[u8]) -> Result<Option<u64>, Error> {
    let document: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let models = document
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let mut context = None;
    for entry in models {
        if entry.get("name").and_then(Value::as_str) != Some(model)
            && entry.get("model").and_then(Value::as_str) != Some(model)
        {
            continue;
        }
        for name in ["name", "model"] {
            if let Some(value) = entry.get(name)
                && value.as_str() != Some(model)
            {
                return Err(invalid());
            }
        }
        if let Some(value) = entry.get("context_length") {
            let value = value.as_u64().filter(|n| *n > 0).ok_or_else(invalid)?;
            if context.is_some_and(|previous| previous != value) {
                return Err(invalid());
            }
            context = Some(value);
        }
    }
    Ok(context)
}

async fn response_bytes(request: reqwest::RequestBuilder) -> Result<Vec<u8>, Error> {
    let mut response = request.send().await.map_err(|_| unavailable())?;
    if response.status() != reqwest::StatusCode::OK
        || response
            .content_length()
            .is_some_and(|length| length > MAX_BYTES as u64)
    {
        return Err(unavailable());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
        if chunk.len() > MAX_BYTES - bytes.len() {
            return Err(unavailable());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(super) fn api_endpoint(base: &url::Url, endpoint: &str) -> url::Url {
    let mut url = base.clone();
    let path = base.path().trim_end_matches('/');
    let prefix = path.strip_suffix("/v1").unwrap_or(path);
    url.set_path(&format!("{prefix}/api/{endpoint}"));
    url
}

impl OllamaProvider {
    /// Reads metadata without loading a model or submitting generation work.
    /// The optional /api/ps observation uses the time left after /api/show.
    pub async fn discover_until(
        &self,
        model: &str,
        credential: Option<&[u8]>,
        deadline: std::time::Instant,
    ) -> Result<ProviderMetadata, Error> {
        if model.trim().is_empty() {
            return Err(invalid());
        }
        let provider = Provider::Ollama(self.clone());
        let client = provider.http_client()?;
        let base = provider.url()?;
        let credential = credential
            .map(|bytes| {
                if super::valid_bearer_token(bytes) {
                    Ok(std::str::from_utf8(bytes).expect("validated ASCII"))
                } else {
                    Err(Error::new(
                        ErrorCode::InvalidConfig,
                        "invalid Ollama credential",
                    ))
                }
            })
            .transpose()?;
        let request = |endpoint: &str, show: bool| -> Result<reqwest::RequestBuilder, Error> {
            let url = api_endpoint(&base, endpoint);
            provider.validate_origin(&url)?;
            let request = if show {
                client
                    .post(url)
                    .json(&serde_json::json!({"model": model, "verbose": false}))
            } else {
                client.get(url)
            };
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(unavailable());
            }
            let request = request.timeout(
                remaining.min(Duration::from_secs(u64::from(self.timeout_seconds.min(5)))),
            );
            Ok(if let Some(credential) = credential {
                request.bearer_auth(credential)
            } else {
                request
            })
        };
        let document = response_bytes(request("show", true)?).await?;
        let mut metadata = parse_show(model, &document)?;
        if let Ok(observation) = request("ps", false)
            && let Ok(document) = response_bytes(observation).await
        {
            metadata.observed_context_tokens = observed_context(model, &document).ok().flatten();
        }
        Ok(metadata)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preserves_native_limits_and_configuration_hints_separately() {
        let metadata = parse_show("namespace/model:tag", br#"{
            "model_info":{"general.architecture":"llama","llama.context_length":131072,"other.context_length":9},
            "parameters":"temperature 0.7\nnum_ctx 4096\nstop quoted words",
            "capabilities":["completion","vision"],"future_field":true
        }"#).unwrap();
        assert_eq!(metadata.model, "namespace/model:tag");
        assert_eq!(metadata.native_context_tokens, Some(131072));
        assert_eq!(metadata.configured_context_tokens, Some(4096));
        assert_eq!(metadata.observed_context_tokens, None);
        assert_eq!(metadata.capabilities.unwrap(), ["completion", "vision"]);
        assert_eq!(
            parse_show("unknown", br#"{"model_info":{}}"#)
                .unwrap()
                .native_context_tokens,
            None
        );
    }

    #[test]
    fn rejects_malformed_recognised_fields_without_echoing_remote_data() {
        for document in [
            json!({}),
            json!({"error":"secret"}),
            json!({"parameters":false}),
            json!({"capabilities":[false]}),
            json!({"model_info":{"general.architecture":0}}),
            json!({"model_info":{"general.architecture":"llama","llama.context_length":0}}),
            json!({"parameters":"num_ctx -1"}),
            json!({"parameters":"num_ctx secret"}),
            json!({"parameters":"num_ctx 4096 extra"}),
            json!({"parameters":"num_ctx 4096\nnum_ctx 8192"}),
        ] {
            let error = parse_show("model", &serde_json::to_vec(&document).unwrap()).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidMetadata);
            assert!(!error.message.contains("secret"));
        }
    }

    #[test]
    fn a_known_blob_with_a_custom_template_keeps_limits_and_uses_the_fallback() {
        let document = json!({
            "model_info": {
                "general.architecture": "qwen3", "qwen3.context_length": 40960,
                "tokenizer.ggml.pre": "qwen2", "tokenizer.ggml.model": "gpt2",
                "tokenizer.ggml.add_bos_token": false
            },
            "modelfile": "FROM /private/models/sha256-3e4cb14174460404e7a233e531675303b2fbf7749c02f91864fe311ab6344e4f",
            "template": "custom"
        });
        let metadata = parse_show("qwen3:4b", &serde_json::to_vec(&document).unwrap()).unwrap();
        assert_eq!(metadata.tokenizer, None);
        assert_eq!(metadata.native_context_tokens, Some(40960));
        let cached = serde_json::to_string(&metadata).unwrap();
        assert!(!cached.contains("/private/"));
        assert!(!cached.contains("tokenizer"));
    }

    #[test]
    fn observes_only_exact_names_and_rejects_conflicts() {
        let document = br#"{"models":[{"name":"namespace/model:tag","model":"namespace/model:tag","context_length":2048},{"name":"model:latest","context_length":8192}]}"#;
        assert_eq!(
            observed_context("namespace/model:tag", document).unwrap(),
            Some(2048)
        );
        assert_eq!(observed_context("model", document).unwrap(), None);
        for document in [br#"{"models":[{"name":"model","model":"other","context_length":1024}]}"#.as_slice(),
            br#"{"models":[{"name":"model","context_length":0}]}"#,
            br#"{"models":[{"name":"model","context_length":1024},{"name":"model","context_length":2048}]}"#] {
            assert!(observed_context("model", document).is_err());
        }
    }
}
