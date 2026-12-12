//! Host-only inspection from current runtime state or stopped-instance caches.

use ethos_core::{
    Error, ErrorCode,
    config::{self, ResolvedConfig},
    home::Home,
    metadata::{MetadataClient, ModelMetadataSnapshot},
    metadata_cache::{self, provider as provider_cache},
    provider_credentials,
};
use model_provider::provider::{self, Provider, ProviderId};
use serde_json::{Value, json};
use std::sync::Arc;

pub async fn inspect(home: &Home, reference: &str) -> Result<Value, Error> {
    provider::selected_model(reference)
        .map_err(|error| Error::new(ErrorCode::InvalidRequest, error.message))?;
    match crate::control::request(
        &home.control_path(),
        crate::control::Operation::ModelInspect {
            model: reference.to_owned(),
        },
    )
    .await?
    {
        Some(report) => Ok(report),
        None => {
            home.validate()?;
            let _lock = home.lock().map_err(crate::unreachable_owner)?;
            let config = config::load_with_sources(&home.config_path())?;
            let (provider, model) = select(&config, reference)?;
            let catalogue = metadata_cache::load(home);
            let discovered = provider_cache::load(home, &provider, model);
            let metadata = ModelMetadataSnapshot {
                catalogue_error: catalogue.as_ref().err().map(|error| error.code),
                catalogue: catalogue.ok().flatten().map(Arc::new),
                discovery_error: discovered.as_ref().err().map(|error| error.code),
                provider: discovered.ok().flatten().map(Arc::new),
            };
            report(&config, &provider, model, &metadata, false)
        }
    }
}

fn select<'a>(config: &ResolvedConfig, reference: &'a str) -> Result<(Provider, &'a str), Error> {
    let (id, model) = provider::selected_model(reference)
        .map_err(|error| Error::new(ErrorCode::InvalidRequest, error.message))?;
    Ok((config.config.provider(id), model))
}

pub async fn running(
    config: &ResolvedConfig,
    home: &Home,
    client: &MetadataClient,
    reference: &str,
) -> Result<Value, Error> {
    let (provider, model) = select(config, reference)?;
    // Inspection needs no OpenAI key. Ollama discovery uses its optional stored key.
    let credential = if provider.id() == ProviderId::Ollama {
        let home = Home {
            path: home.path.clone(),
            source: home.source,
        };
        tokio::task::spawn_blocking(move || provider_credentials::read(&home, "ollama"))
            .await
            .map_err(|_| Error::new(ErrorCode::Unavailable, "credential read failed"))??
    } else {
        None
    };
    let metadata = client
        .resolve(provider.clone(), model.to_owned(), credential)
        .await?;
    report(config, &provider, model, &metadata, true)
}

fn report(
    config: &ResolvedConfig,
    provider: &Provider,
    model: &str,
    metadata: &ModelMetadataSnapshot,
    running: bool,
) -> Result<Value, Error> {
    let limits = are::limits::resolve(
        provider,
        model,
        metadata,
        config.config.are.fallback_context_tokens,
        config.are_fallback_source,
    )?;
    let pricing = if limits
        .catalogue_entry
        .as_ref()
        .is_some_and(|entry| !entry.prices.is_empty())
    {
        "request_dependent"
    } else {
        "unknown"
    };
    let (budget, budget_error) =
        match are::budget::resolve(&limits, &Default::default(), std::iter::empty::<&str>()) {
            Ok(budget) => (Some(budget), None),
            Err(error) => (None, Some(error)),
        };
    let connection = match provider {
        Provider::OpenAi(settings) => json!(settings),
        Provider::Ollama(settings) => json!(settings),
    };
    let result = json!({
        "provider_id": provider.id(), "model": model, "connection": connection,
        "state": if running { "running" } else { "stopped" },
        "refresh_observation": if running { "runtime_snapshot" } else { "not_checked_while_stopped" },
        "catalogue_source": model_provider::metadata::download::SOURCE,
        "catalogue_fetched_at": metadata.catalogue.as_ref().map(|cache| cache.fetched_at()),
        "catalogue_validated_at": metadata.catalogue.as_ref().map(|cache| cache.validated_at()),
        "provider_fetched_at": metadata.provider.as_ref().map(|cache| cache.fetched_at()),
        "limits": limits, "budget": budget, "budget_error": budget_error,
        "budget_basis": "no prompt or agent options supplied",
        "pricing_selection": pricing, "pricing_tier": Value::Null,
    });
    // Retain complete qualifiers and diagnostics. An oversized report fails
    // explicitly rather than silently omitting fields from an inspection.
    if serde_json::to_vec(&result)
        .map_err(|_| {
            Error::new(
                ErrorCode::CriticalFailure,
                "could not encode model inspection",
            )
        })?
        .len()
        > 60 * 1024
    {
        return Err(Error::new(
            ErrorCode::Unavailable,
            "model inspection exceeds the control response limit",
        ));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_inspections_fail_without_truncating_model_identity() {
        let config = ResolvedConfig {
            config: serde_json::from_value(json!({"schema_version": 1})).unwrap(),
            logging_source: config::ValueSource::Default,
            shutdown_source: config::ValueSource::Default,
            api_source: config::ValueSource::Default,
            are_fallback_source: config::ValueSource::Default,
        };
        let provider = config.config.provider(ProviderId::OpenAi);
        let error = report(
            &config,
            &provider,
            &"x".repeat(64 * 1024),
            &ModelMetadataSnapshot::default(),
            false,
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert!(error.message.contains("control response limit"));
    }
}
