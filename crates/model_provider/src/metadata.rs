//! Normalises understood LiteLLM fields without requiring model registration.
//! The instance service retains the full raw document and its source revision.

use crate::{Error, ErrorCode, provider::ProviderId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub mod download;

pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
pub const LITELLM_LICENCE: &str = include_str!("../LITELLM-LICENSE");

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelMetadata {
    pub provider_id: ProviderId,
    pub name: String,
    /// LiteLLM's max_input_tokens is an input ceiling, never a total window.
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub supported_endpoints: Option<Vec<String>>,
    pub capabilities: BTreeMap<String, bool>,
    /// Original USD/token rate names retain tier and processing qualifiers.
    /// Cost accounting must interpret the applicable qualifiers before use.
    pub prices: BTreeMap<String, f64>,
    pub price_source: Option<String>,
    pub deprecation_date: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Metadata {
    pub models: Vec<ModelMetadata>,
}

fn invalid() -> Error {
    Error::new(
        ErrorCode::InvalidMetadata,
        "invalid model metadata document or recognised field",
    )
}

fn field<T: DeserializeOwned>(record: &Map<String, Value>, name: &str) -> Result<Option<T>, Error> {
    record
        .get(name)
        .filter(|value| !value.is_null())
        .map(|value| serde_json::from_value(value.clone()).map_err(|_| invalid()))
        .transpose()
}

// Preserve duplicate detection before serde_json::Value can overwrite a record.
struct Records(BTreeMap<String, Value>);

impl<'de> Deserialize<'de> for Records {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Records;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a model metadata object")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Records, M::Error> {
                let mut records = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    if let Some(previous) = records.insert(key, value.clone())
                        && previous != value
                    {
                        return Err(serde::de::Error::custom("conflicting model records"));
                    }
                }
                Ok(Records(records))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

impl Metadata {
    pub fn parse(document: &[u8]) -> Result<Self, Error> {
        if document.len() > MAX_DOCUMENT_BYTES {
            return Err(invalid());
        }
        let Records(records) = serde_json::from_slice(document).map_err(|_| invalid())?;
        let mut models = BTreeMap::new();
        for (key, value) in records {
            if key == "sample_spec" {
                continue;
            }
            let Some(record) = value.as_object() else {
                continue;
            };
            let provider = match field::<String>(record, "litellm_provider")?.as_deref() {
                Some("openai") => ProviderId::OpenAi,
                Some("ollama") => ProviderId::Ollama,
                _ => continue,
            };
            let mode = field::<String>(record, "mode")?;
            let endpoints: Option<Vec<String>> = field(record, "supported_endpoints")?;
            let chat = match mode.as_deref() {
                Some("chat") => true,
                None => endpoints.as_ref().is_some_and(|values| {
                    values
                        .iter()
                        .any(|endpoint| endpoint == "/v1/chat/completions")
                }),
                _ => false,
            };
            if !chat {
                continue;
            }
            let prefix = format!("{}/", provider.as_str());
            let name = key.strip_prefix(&prefix).unwrap_or(&key).to_owned();
            if name.trim().is_empty() {
                return Err(invalid());
            }
            let max_input_tokens = field::<u64>(record, "max_input_tokens")?;
            let max_output_tokens = field::<u64>(record, "max_output_tokens")?;
            if max_input_tokens == Some(0) || max_output_tokens == Some(0) {
                return Err(invalid());
            }
            let mut capabilities = BTreeMap::new();
            for name in [
                "supports_function_calling",
                "supports_system_messages",
                "supports_reasoning",
                "supports_none_reasoning_effort",
                "supports_parallel_function_calling",
                "supports_native_streaming",
                "supports_temperature",
            ] {
                if let Some(value) = field::<bool>(record, name)? {
                    capabilities.insert(name.to_owned(), value);
                }
            }
            let mut prices = BTreeMap::new();
            for name in record.keys().filter(|name| {
                [
                    "input_cost_per_token",
                    "output_cost_per_token",
                    "cache_read_input_token_cost",
                    "cache_creation_input_token_cost",
                    "output_cost_per_reasoning_token",
                ]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            }) {
                if let Some(rate) = field::<f64>(record, name)? {
                    if !rate.is_finite() || rate < 0.0 {
                        return Err(invalid());
                    }
                    prices.insert(name.clone(), rate);
                }
            }
            let model = ModelMetadata {
                provider_id: provider,
                name: name.clone(),
                max_input_tokens,
                max_output_tokens,
                supported_endpoints: endpoints,
                capabilities,
                prices,
                price_source: field(record, "source")?,
                deprecation_date: field(record, "deprecation_date")?,
            };
            if let Some(previous) = models.insert((provider, name), model.clone())
                && previous != model
            {
                return Err(invalid());
            }
        }
        if models.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            models: models.into_values().collect(),
        })
    }

    pub fn find(&self, provider: ProviderId, name: &str) -> Option<&ModelMetadata> {
        self.models
            .iter()
            .find(|model| model.provider_id == provider && model.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record() -> Value {
        json!({"litellm_provider": "openai", "mode": "chat"})
    }

    fn parse(value: Value) -> Result<Metadata, Error> {
        Metadata::parse(&serde_json::to_vec(&value).unwrap())
    }

    #[test]
    fn retains_understood_fields_and_opaque_names() {
        let metadata = parse(json!({
            "sample_spec": {"max_input_tokens": "example"},
            "gpt-example": {
                "litellm_provider": "openai", "mode": "chat",
                "max_input_tokens": 32768, "max_output_tokens": 4096,
                "supported_endpoints": ["/v1/chat/completions"],
                "supports_function_calling": false,
                "input_cost_per_token": 0.00001,
                "input_cost_per_token_above_128k_tokens": 0.00002,
                "cache_read_input_token_cost": 0.0,
                "source": "https://example.com/prices", "deprecation_date": "2026-01-01",
                "future_extension": {"arbitrary": [1, 2]}
            },
            "ollama/namespace/model:tag": {
                "litellm_provider": "ollama", "mode": "chat", "max_tokens": 999,
                "max_input_tokens": null, "input_cost_per_token": 0
            },
            "embedding": {"litellm_provider": "openai", "mode": "embedding"},
            "other": {"litellm_provider": "another_provider", "max_input_tokens": "ignored"}
        }))
        .unwrap();
        assert_eq!(metadata.models.len(), 2);
        let openai = metadata.find(ProviderId::OpenAi, "gpt-example").unwrap();
        assert_eq!(openai.max_input_tokens, Some(32768));
        assert_eq!(openai.max_output_tokens, Some(4096));
        assert!(!openai.capabilities["supports_function_calling"]);
        assert_eq!(openai.prices.len(), 3);
        assert_eq!(
            openai.prices["input_cost_per_token_above_128k_tokens"],
            0.00002
        );
        assert_eq!(
            openai.price_source.as_deref(),
            Some("https://example.com/prices")
        );
        assert_eq!(openai.deprecation_date.as_deref(), Some("2026-01-01"));
        let ollama = metadata
            .find(ProviderId::Ollama, "namespace/model:tag")
            .unwrap();
        assert_eq!(ollama.max_input_tokens, None);
        assert_eq!(ollama.max_output_tokens, None);
        assert_eq!(ollama.prices["input_cost_per_token"], 0.0);
        assert!(
            metadata
                .find(ProviderId::OpenAi, "namespace/model:tag")
                .is_none()
        );
    }

    #[test]
    fn accepts_missing_bounds_and_endpoint_identified_chat_records() {
        let metadata = parse(json!({
            "unknown": record(),
            "endpoint-only": {"litellm_provider": "openai", "supported_endpoints": ["/v1/chat/completions"]},
            "responses-only": {"litellm_provider": "openai", "mode": "chat", "supported_endpoints": ["/v1/responses"]}
        })).unwrap();
        let unknown = metadata.find(ProviderId::OpenAi, "unknown").unwrap();
        assert_eq!(unknown.max_input_tokens, None);
        assert!(unknown.prices.is_empty());
        assert!(metadata.find(ProviderId::OpenAi, "endpoint-only").is_some());
        // Endpoint restrictions survive parsing for the ARE's adapter check.
        assert_eq!(
            metadata
                .find(ProviderId::OpenAi, "responses-only")
                .unwrap()
                .supported_endpoints
                .as_ref()
                .unwrap(),
            &["/v1/responses"]
        );
    }

    #[test]
    fn rejects_invalid_recognised_fields_without_echoing_remote_content() {
        for (name, value) in [
            ("max_input_tokens", json!(0)),
            ("max_output_tokens", json!(-1)),
            ("max_input_tokens", json!(1.5)),
            ("max_input_tokens", json!("secret")),
            ("supports_function_calling", json!("secret")),
            ("supported_endpoints", json!([false])),
            ("input_cost_per_token", json!(-0.1)),
            ("output_cost_per_token_priority", json!("secret")),
            ("source", json!(["secret"])),
            ("deprecation_date", json!(false)),
        ] {
            let mut candidate = record();
            candidate[name] = value;
            let error = parse(json!({"model": candidate})).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidMetadata, "{name}");
            assert!(!error.message.contains("secret"));
        }
        for bytes in [
            b"[]".as_slice(),
            b"{}",
            b"null",
            b"{",
            b"{\"error\":\"secret\"}",
        ] {
            assert!(Metadata::parse(bytes).is_err());
        }
        assert!(parse(json!({"openai/": record()})).is_err());
        assert!(Metadata::parse(&vec![b' '; MAX_DOCUMENT_BYTES + 1]).is_err());
    }

    #[test]
    fn collapses_equivalent_identities_and_rejects_conflicts() {
        let same = parse(json!({"model": record(), "openai/model": record()})).unwrap();
        assert_eq!(same.models.len(), 1);
        let mut conflicting = record();
        conflicting["max_input_tokens"] = json!(1024);
        assert!(parse(json!({"model": record(), "openai/model": conflicting})).is_err());
        assert!(Metadata::parse(br#"{"model":{"litellm_provider":"openai","mode":"chat"},"model":{"litellm_provider":"openai","mode":"chat","max_input_tokens":1024}}"#).is_err());
    }
}
