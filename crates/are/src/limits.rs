//! ARE-owned interpretation of discovered bounds and explicit assumptions.

use ethos_core::{Error, ErrorCode, config::ValueSource, metadata::ModelMetadataSnapshot};
use model_provider::{
    metadata::ModelMetadata,
    provider::{OllamaMetadata, Provider, ProviderId},
};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowSource {
    Fallback,
    OllamaNativeCeiling,
    OllamaConfiguredHint,
    OllamaLoadedObservation,
}

/// A conservative budgeting assumption, without a guaranteed server window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AssumedWindow {
    pub tokens: u64,
    pub source: WindowSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FallbackContext {
    pub tokens: u64,
    pub source: ValueSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum Diagnostic {
    CatalogueEndpointMismatch,
    ProviderMetadataIgnored,
    InputCeilingAboveAssumedWindow,
    OutputCeilingAboveAssumedWindow,
    LoadedContextDiffersFromConfigured,
    DeprecationNotice { date: String },
}

/// Selected metadata remains immutable when configuration or discovery changes.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ModelLimits {
    pub assumed_context_window: Option<AssumedWindow>,
    pub input_ceiling_tokens: Option<u64>,
    pub output_ceiling_tokens: Option<u64>,
    pub fallback: Option<FallbackContext>,
    pub provider_hints: Option<OllamaMetadata>,
    /// Eligible fields and qualified prices for this exact identity and endpoint.
    /// Missing prices remain unknown; cost selection follows in the usage ledger.
    pub catalogue_entry: Option<ModelMetadata>,
    pub catalogue_revision: Option<String>,
    pub provider_revision: Option<String>,
    pub catalogue_refresh_error: Option<ErrorCode>,
    pub provider_discovery_error: Option<ErrorCode>,
    pub diagnostics: Vec<Diagnostic>,
}

pub fn resolve(
    provider: &Provider,
    model: &str,
    metadata: &ModelMetadataSnapshot,
    fallback_tokens: u64,
    fallback_source: ValueSource,
) -> Result<ModelLimits, Error> {
    if fallback_tokens == 0 {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "are.fallback_context_tokens must be positive",
        ));
    }
    if model.trim().is_empty() {
        return Err(Error::new(
            ErrorCode::InvalidRequest,
            "model name must not be empty",
        ));
    }
    provider
        .validate()
        .map_err(|error| Error::new(ErrorCode::InvalidConfig, error.message))?;
    let mut diagnostics = Vec::new();
    let entry = metadata
        .catalogue
        .as_ref()
        .and_then(|cache| cache.metadata().find(provider.id(), model));
    if let Some(date) = entry.and_then(|entry| entry.deprecation_date.as_ref()) {
        diagnostics.push(Diagnostic::DeprecationNotice { date: date.clone() });
    }
    let catalogue_entry = entry
        .filter(|entry| {
            let compatible = entry.supported_endpoints.as_ref().is_none_or(|endpoints| {
                endpoints
                    .iter()
                    .any(|endpoint| endpoint == "/v1/chat/completions")
            });
            if !compatible {
                diagnostics.push(Diagnostic::CatalogueEndpointMismatch);
            }
            compatible
        })
        .cloned();
    let input_ceiling_tokens = catalogue_entry
        .as_ref()
        .and_then(|entry| entry.max_input_tokens);
    let output_ceiling_tokens = catalogue_entry
        .as_ref()
        .and_then(|entry| entry.max_output_tokens);
    let source = provider
        .url()
        .map_err(|error| Error::new(ErrorCode::InvalidConfig, error.message))?;
    let record = metadata.provider.as_ref().filter(|record| {
        let hints = record.metadata();
        let valid = provider.id() == ProviderId::Ollama
            && hints.model == model
            && record.source() == source.as_str()
            && ![
                hints.native_context_tokens,
                hints.configured_context_tokens,
                hints.observed_context_tokens,
            ]
            .contains(&Some(0));
        if !valid {
            diagnostics.push(Diagnostic::ProviderMetadataIgnored);
        }
        valid
    });
    let provider_hints = record.map(|record| record.metadata().clone());
    let fallback = input_ceiling_tokens.is_none().then_some(FallbackContext {
        tokens: fallback_tokens,
        source: fallback_source,
    });
    let mut window = fallback.as_ref().map(|fallback| AssumedWindow {
        tokens: fallback.tokens,
        source: WindowSource::Fallback,
    });
    if let Some(hints) = &provider_hints {
        for (tokens, source) in [
            (
                hints.native_context_tokens,
                WindowSource::OllamaNativeCeiling,
            ),
            (
                hints.configured_context_tokens,
                WindowSource::OllamaConfiguredHint,
            ),
            (
                hints.observed_context_tokens,
                WindowSource::OllamaLoadedObservation,
            ),
        ] {
            if let Some(tokens) = tokens
                && window.as_ref().is_none_or(|window| tokens < window.tokens)
            {
                window = Some(AssumedWindow { tokens, source });
            }
        }
        if let (Some(configured), Some(observed)) = (
            hints.configured_context_tokens,
            hints.observed_context_tokens,
        ) && configured != observed
        {
            diagnostics.push(Diagnostic::LoadedContextDiffersFromConfigured);
        }
    }
    if let Some(window) = &window {
        if input_ceiling_tokens.is_some_and(|ceiling| ceiling > window.tokens) {
            diagnostics.push(Diagnostic::InputCeilingAboveAssumedWindow);
        }
        if output_ceiling_tokens.is_some_and(|ceiling| ceiling > window.tokens) {
            diagnostics.push(Diagnostic::OutputCeilingAboveAssumedWindow);
        }
    }
    Ok(ModelLimits {
        assumed_context_window: window,
        input_ceiling_tokens,
        output_ceiling_tokens,
        fallback,
        provider_hints,
        catalogue_entry,
        catalogue_revision: metadata
            .catalogue
            .as_ref()
            .map(|cache| cache.revision().to_owned()),
        provider_revision: record.map(|cache| cache.revision().to_owned()),
        catalogue_refresh_error: metadata.catalogue_error,
        provider_discovery_error: metadata.discovery_error,
        diagnostics,
    })
}
