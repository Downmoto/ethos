//! ARE-owned interpretation of discovered bounds and explicit assumptions.

use ethos_core::{Error, ErrorCode, config::ValueSource, metadata::ModelMetadataSnapshot};
use model_provider::{
    metadata::{ModelMetadata, ProviderMetadata},
    provider::Provider,
};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowSource {
    Fallback,
    Catalogue,
    ProviderNativeCeiling,
    ProviderConfiguredHint,
    ProviderObservation,
}

/// The total window used for budgeting, with its source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ContextWindow {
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
    InputCeilingAboveContextWindow,
    OutputCeilingAboveContextWindow,
    ObservedContextDiffersFromConfigured,
    DeprecationNotice,
}

/// Selected metadata remains immutable when configuration or discovery changes.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ModelLimits {
    #[serde(skip)]
    pub(crate) tokenizer: Option<model_provider::tokens::ChatTokenizer>,
    pub context_window: Option<ContextWindow>,
    pub input_ceiling_tokens: Option<u64>,
    pub output_ceiling_tokens: Option<u64>,
    pub fallback: Option<FallbackContext>,
    pub provider_hints: Option<ProviderMetadata>,
    /// Eligible fields and qualified prices for this exact identity and protocol.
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
        .and_then(|cache| cache.metadata().find(provider.id().as_str(), model));
    if entry.and_then(|entry| entry.status.as_deref()) == Some("deprecated") {
        diagnostics.push(Diagnostic::DeprecationNotice);
    }
    let catalogue_entry = entry
        .filter(|entry| {
            let compatible = entry
                .protocols
                .iter()
                .any(|protocol| protocol == provider.generation_protocol());
            if !compatible {
                diagnostics.push(Diagnostic::CatalogueEndpointMismatch);
            }
            compatible
        })
        .cloned();
    let catalogue_window = catalogue_entry
        .as_ref()
        .and_then(|entry| entry.limits.context);
    let input_ceiling_tokens = catalogue_entry
        .as_ref()
        .and_then(|entry| entry.limits.input);
    let output_ceiling_tokens = catalogue_entry
        .as_ref()
        .and_then(|entry| entry.limits.output);
    let source = provider
        .url()
        .map_err(|error| Error::new(ErrorCode::InvalidConfig, error.message))?;
    let record = metadata.provider.as_ref().filter(|record| {
        let hints = record.metadata();
        let valid = record.provider_id() == provider.id()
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
    let fallback =
        (catalogue_window.is_none() && input_ceiling_tokens.is_none()).then_some(FallbackContext {
            tokens: fallback_tokens,
            source: fallback_source,
        });
    let mut window = catalogue_window
        .map(|tokens| ContextWindow {
            tokens,
            source: WindowSource::Catalogue,
        })
        .or_else(|| {
            fallback.as_ref().map(|fallback| ContextWindow {
                tokens: fallback.tokens,
                source: WindowSource::Fallback,
            })
        });
    if let Some(hints) = &provider_hints {
        for (tokens, source) in [
            (
                hints.native_context_tokens,
                WindowSource::ProviderNativeCeiling,
            ),
            (
                hints.configured_context_tokens,
                WindowSource::ProviderConfiguredHint,
            ),
            (
                hints.observed_context_tokens,
                WindowSource::ProviderObservation,
            ),
        ] {
            if let Some(tokens) = tokens
                && window.as_ref().is_none_or(|window| tokens < window.tokens)
            {
                window = Some(ContextWindow { tokens, source });
            }
        }
        if let (Some(configured), Some(observed)) = (
            hints.configured_context_tokens,
            hints.observed_context_tokens,
        ) && configured != observed
        {
            diagnostics.push(Diagnostic::ObservedContextDiffersFromConfigured);
        }
    }
    if let Some(window) = &window {
        if input_ceiling_tokens.is_some_and(|ceiling| ceiling > window.tokens) {
            diagnostics.push(Diagnostic::InputCeilingAboveContextWindow);
        }
        if output_ceiling_tokens.is_some_and(|ceiling| ceiling > window.tokens) {
            diagnostics.push(Diagnostic::OutputCeilingAboveContextWindow);
        }
    }
    Ok(ModelLimits {
        tokenizer: provider.chat_tokenizer(
            model,
            provider_hints
                .as_ref()
                .filter(|_| metadata.discovery_error.is_none()),
        ),
        context_window: window,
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
