use are::limits::{self, Diagnostic, WindowSource};
use ethos_core::{
    config::ValueSource,
    metadata::ModelMetadataSnapshot,
    metadata_cache::{CachedMetadata, provider::CachedProviderMetadata},
};
use model_provider::provider::{OllamaMetadata, OllamaProvider, Provider};
use std::sync::Arc;

fn catalogue(document: &str) -> ModelMetadataSnapshot {
    ModelMetadataSnapshot {
        catalogue: Some(Arc::new(
            CachedMetadata::new(document.as_bytes().to_vec(), None, 100).unwrap(),
        )),
        ..Default::default()
    }
}

fn hints(
    model: &str,
    native: u64,
    configured: Option<u64>,
    observed: Option<u64>,
) -> Arc<CachedProviderMetadata> {
    Arc::new(
        CachedProviderMetadata::new(
            &OllamaProvider::default(),
            OllamaMetadata {
                model: model.into(),
                native_context_tokens: Some(native),
                configured_context_tokens: configured,
                observed_context_tokens: observed,
                capabilities: None,
            },
            100,
        )
        .unwrap(),
    )
}

#[test]
fn unknown_models_use_an_explicit_default_or_configured_assumption() {
    let provider = Provider::OpenAi(Default::default());
    let default = limits::resolve(
        &provider,
        "unknown/model:tag",
        &Default::default(),
        128000,
        ValueSource::Default,
    )
    .unwrap();
    assert_eq!(default.assumed_context_window.unwrap().tokens, 128000);
    assert_eq!(default.fallback.unwrap().source, ValueSource::Default);
    assert!(default.catalogue_entry.is_none());
    assert_eq!(default.input_ceiling_tokens, None);
    assert_eq!(default.output_ceiling_tokens, None);
    let configured = limits::resolve(
        &provider,
        "unknown/model:tag",
        &Default::default(),
        64000,
        ValueSource::File,
    )
    .unwrap();
    assert_eq!(configured.assumed_context_window.unwrap().tokens, 64000);
    assert_eq!(configured.fallback.unwrap().source, ValueSource::File);
    assert!(
        limits::resolve(
            &provider,
            "model",
            &Default::default(),
            0,
            ValueSource::File
        )
        .is_err()
    );
}

#[test]
fn input_ceilings_keep_their_semantics_and_match_exact_provider_and_name() {
    let snapshot = catalogue(
        r#"{
        "same-model":{"litellm_provider":"openai","mode":"chat","max_input_tokens":32768,"max_output_tokens":4096},
        "ollama/namespace/model:tag":{"litellm_provider":"ollama","mode":"chat","max_input_tokens":2048,"max_tokens":999999,"input_cost_per_token":0},
        "legacy":{"litellm_provider":"openai","mode":"chat","max_tokens":999999}
    }"#,
    );
    let openai = Provider::OpenAi(Default::default());
    let known = limits::resolve(
        &openai,
        "same-model",
        &snapshot,
        128000,
        ValueSource::Default,
    )
    .unwrap();
    assert_eq!(known.input_ceiling_tokens, Some(32768));
    assert_eq!(known.output_ceiling_tokens, Some(4096));
    assert!(known.assumed_context_window.is_none());
    assert!(known.fallback.is_none());
    assert!(known.catalogue_revision.is_some());
    assert!(known.catalogue_entry.unwrap().prices.is_empty());
    let local = limits::resolve(
        &Provider::Ollama(Default::default()),
        "namespace/model:tag",
        &snapshot,
        128000,
        ValueSource::Default,
    )
    .unwrap();
    assert_eq!(local.input_ceiling_tokens, Some(2048));
    assert!(local.assumed_context_window.is_none());
    assert_eq!(
        local.catalogue_entry.unwrap().prices["input_cost_per_token"],
        0.0
    );
    for model in ["namespace/model:tag", "same-Model", "legacy"] {
        let missing =
            limits::resolve(&openai, model, &snapshot, 128000, ValueSource::Default).unwrap();
        assert_eq!(missing.assumed_context_window.unwrap().tokens, 128000);
    }
}

#[test]
fn provider_caps_remain_assumptions_and_choose_the_tighter_compatible_budget() {
    let mut snapshot = catalogue(
        r#"{"ollama/model":{"litellm_provider":"ollama","mode":"chat","max_input_tokens":32768,"max_output_tokens":8192}}"#,
    );
    snapshot.provider = Some(hints("model", 131072, Some(8192), Some(4096)));
    let provider = Provider::Ollama(Default::default());
    let resolved =
        limits::resolve(&provider, "model", &snapshot, 128000, ValueSource::Default).unwrap();
    let window = resolved.assumed_context_window.unwrap();
    assert_eq!(window.tokens, 4096);
    assert_eq!(window.source, WindowSource::OllamaLoadedObservation);
    assert_eq!(resolved.input_ceiling_tokens, Some(32768));
    assert_eq!(resolved.output_ceiling_tokens, Some(8192));
    assert!(resolved.fallback.is_none());
    assert!(
        resolved
            .diagnostics
            .contains(&Diagnostic::InputCeilingAboveAssumedWindow)
    );
    assert!(
        resolved
            .diagnostics
            .contains(&Diagnostic::OutputCeilingAboveAssumedWindow)
    );
    assert!(
        resolved
            .diagnostics
            .contains(&Diagnostic::LoadedContextDiffersFromConfigured)
    );
    snapshot.catalogue = None;
    snapshot.provider = Some(hints("model", 2048, None, None));
    let capped =
        limits::resolve(&provider, "model", &snapshot, 128000, ValueSource::Default).unwrap();
    assert_eq!(capped.assumed_context_window.unwrap().tokens, 2048);
    assert_eq!(capped.fallback.unwrap().tokens, 128000);
    let smaller = limits::resolve(&provider, "model", &snapshot, 1024, ValueSource::File).unwrap();
    assert_eq!(
        smaller.assumed_context_window.unwrap().source,
        WindowSource::Fallback
    );
    assert_eq!(smaller.fallback.unwrap().source, ValueSource::File);
}

#[test]
fn provider_records_from_another_identity_or_connection_supply_no_bounds() {
    let snapshot = ModelMetadataSnapshot {
        provider: Some(hints("model", 1024, None, None)),
        ..Default::default()
    };
    for (provider, model) in [
        (Provider::OpenAi(Default::default()), "model"),
        (Provider::Ollama(Default::default()), "other"),
        (
            Provider::Ollama(OllamaProvider {
                base_url: "http://127.0.0.1:11435/v1".into(),
                ..Default::default()
            }),
            "model",
        ),
    ] {
        let resolved =
            limits::resolve(&provider, model, &snapshot, 128000, ValueSource::Default).unwrap();
        assert_eq!(resolved.assumed_context_window.unwrap().tokens, 128000);
        assert!(resolved.provider_hints.is_none());
        assert!(resolved.provider_revision.is_none());
        assert!(
            resolved
                .diagnostics
                .contains(&Diagnostic::ProviderMetadataIgnored)
        );
    }
}

#[test]
fn mismatched_endpoints_supply_no_bounds_or_prices_and_deprecation_is_diagnostic() {
    let snapshot = catalogue(
        r#"{
        "responses":{"litellm_provider":"openai","mode":"chat","supported_endpoints":["/v1/responses"],"max_input_tokens":8192,"input_cost_per_token":1},
        "deprecated":{"litellm_provider":"openai","mode":"chat","supported_endpoints":["/v1/chat/completions"],"max_input_tokens":4096,"deprecation_date":"2025-01-01"}
    }"#,
    );
    let provider = Provider::OpenAi(Default::default());
    let unsupported = limits::resolve(
        &provider,
        "responses",
        &snapshot,
        128000,
        ValueSource::Default,
    )
    .unwrap();
    assert!(unsupported.catalogue_entry.is_none());
    assert_eq!(unsupported.input_ceiling_tokens, None);
    assert_eq!(unsupported.assumed_context_window.unwrap().tokens, 128000);
    assert!(
        unsupported
            .diagnostics
            .contains(&Diagnostic::CatalogueEndpointMismatch)
    );
    let deprecated = limits::resolve(
        &provider,
        "deprecated",
        &snapshot,
        128000,
        ValueSource::Default,
    )
    .unwrap();
    assert_eq!(deprecated.input_ceiling_tokens, Some(4096));
    assert!(
        deprecated
            .diagnostics
            .contains(&Diagnostic::DeprecationNotice {
                date: "2025-01-01".into()
            })
    );
    assert!(
        CachedMetadata::new(
            br#"{"bad":{"litellm_provider":"openai","mode":"chat","max_input_tokens":0}}"#.to_vec(),
            None,
            100
        )
        .is_err()
    );
}
