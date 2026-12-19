//! Provider catalogue records and observations used for model budgeting.

use crate::{Error, ErrorCode};
use serde::{
    Deserialize, Serialize,
    de::{MapAccess, Visitor},
};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, fmt, marker::PhantomData};

pub mod download;

pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
pub const MODELS_DEV_LICENCE: &str = include_str!("../MODELS-DEV-LICENSE");

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ModelMetadata {
    pub canonical_id: Option<String>,
    pub limits: TokenLimits,
    pub capabilities: ModelCapabilities,
    pub protocols: Vec<String>,
    /// Models.dev's qualified prices, in USD per million tokens for text token rates.
    pub prices: Map<String, Value>,
    pub status: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct TokenLimits {
    pub context: Option<u64>,
    pub input: Option<u64>,
    pub output: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ModelCapabilities {
    pub temperature: Option<bool>,
    pub structured_output: Option<bool>,
    pub tools: Option<FeatureSupport>,
    pub reasoning: Option<FeatureSupport>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct FeatureSupport {
    pub supported: bool,
}

/// Reported by a particular provider connection. These observations may differ
/// from the window available to a future generation request.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProviderMetadata {
    pub model: String,
    pub native_context_tokens: Option<u64>,
    pub configured_context_tokens: Option<u64>,
    pub observed_context_tokens: Option<u64>,
    /// Absent in older cache records. Preserve their original revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenizer: Option<crate::tokens::ChatTokenizer>,
    pub capabilities: Option<Vec<String>>,
}

#[derive(Clone, Debug)]
pub struct Metadata {
    providers: BTreeMap<String, BTreeMap<String, ModelMetadata>>,
}

#[derive(Deserialize)]
struct ProviderRecord {
    id: String,
    models: UniqueMap<ModelRecord>,
}

#[derive(Deserialize)]
struct ModelRecord {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    canonical_id: Option<String>,
    #[serde(default)]
    limit: TokenLimits,
    #[serde(default)]
    capabilities: ModelCapabilities,
    #[serde(default)]
    api: BTreeMap<String, Map<String, Value>>,
    #[serde(default)]
    cost: Map<String, Value>,
    status: Option<String>,
}

fn invalid() -> Error {
    Error::new(
        ErrorCode::InvalidMetadata,
        "invalid Models.dev catalogue or recognised field",
    )
}

// Check identities before a JSON object can overwrite duplicate entries.
struct UniqueMap<T>(BTreeMap<String, T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for UniqueMap<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for UniqueVisitor<T> {
            type Value = UniqueMap<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object with unique IDs")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut entries = BTreeMap::new();
                while let Some((key, value)) = map.next_entry()? {
                    if entries.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate catalogue ID"));
                    }
                }
                Ok(UniqueMap(entries))
            }
        }

        deserializer.deserialize_map(UniqueVisitor(PhantomData))
    }
}

impl Metadata {
    pub fn parse(document: &[u8]) -> Result<Self, Error> {
        if document.len() > MAX_DOCUMENT_BYTES {
            return Err(invalid());
        }
        let UniqueMap(providers) =
            serde_json::from_slice::<UniqueMap<ProviderRecord>>(document).map_err(|_| invalid())?;
        let mut catalogue = BTreeMap::new();
        for (provider_id, provider) in providers {
            if provider_id.trim().is_empty() || provider_id != provider.id {
                return Err(invalid());
            }
            let mut models = BTreeMap::new();
            for (id, record) in provider.models.0 {
                if id.trim().is_empty() || id != record.id {
                    return Err(invalid());
                }
                if record.kind != "chat" {
                    continue;
                }
                let mut limits = record.limit;
                // The published catalogue uses zero when a token bound is unavailable.
                limits.context = limits.context.filter(|tokens| *tokens > 0);
                limits.input = limits.input.filter(|tokens| *tokens > 0);
                limits.output = limits.output.filter(|tokens| *tokens > 0);
                if let Some(text) = record.cost.get("text") {
                    let text = text.as_object().ok_or_else(invalid)?;
                    for rate in ["input", "output"]
                        .into_iter()
                        .filter_map(|name| text.get(name))
                    {
                        if !rate
                            .get("price")
                            .and_then(Value::as_f64)
                            .is_some_and(|price| price >= 0.0)
                        {
                            return Err(invalid());
                        }
                    }
                }
                models.insert(
                    id,
                    ModelMetadata {
                        canonical_id: record.canonical_id,
                        limits,
                        capabilities: record.capabilities,
                        protocols: record.api.into_keys().collect(),
                        prices: record.cost,
                        status: record.status,
                    },
                );
            }
            if !models.is_empty() {
                catalogue.insert(provider_id, models);
            }
        }
        if catalogue.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            providers: catalogue,
        })
    }

    /// Looks up the exact model ID served by the selected provider.
    pub fn find(&self, provider: &str, model: &str) -> Option<&ModelMetadata> {
        self.providers.get(provider)?.get(model)
    }
}
