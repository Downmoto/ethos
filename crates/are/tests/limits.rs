use are::limits::{self, Diagnostic, WindowSource};
use ethos_core::{
    config::ValueSource,
    metadata::ModelMetadataSnapshot,
    metadata_cache::{CachedMetadata, provider::CachedProviderMetadata},
};
use model_provider::{
    metadata::ProviderMetadata,
    provider::{OllamaProvider, Provider},
};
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
            &Provider::Ollama(Default::default()),
            ProviderMetadata {
                model: model.into(),
                native_context_tokens: Some(native),
                configured_context_tokens: configured,
                observed_context_tokens: observed,
                tokenizer: None,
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
    assert_eq!(default.context_window.unwrap().tokens, 128000);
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
    assert_eq!(configured.context_window.unwrap().tokens, 64000);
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
        "openai":{"id":"openai","models":{
          "same-model":{"id":"same-model","type":"chat","limit":{"input":32768,"output":4096},"api":{"chat-completions":{}}},
          "unbounded":{"id":"unbounded","type":"chat","limit":{"context":0},"api":{"chat-completions":{}}}
        }},
        "ollama":{"id":"ollama","models":{
          "namespace/model:tag":{"id":"namespace/model:tag","type":"chat","limit":{"input":2048},"api":{"ollama-chat":{}},"cost":{"text":{"input":{"price":0}}}}
        }}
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
    assert!(known.context_window.is_none());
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
    assert!(local.context_window.is_none());
    assert_eq!(
        local.catalogue_entry.unwrap().prices["text"]["input"]["price"],
        0.0
    );
    for model in ["namespace/model:tag", "same-Model", "unbounded"] {
        let missing =
            limits::resolve(&openai, model, &snapshot, 128000, ValueSource::Default).unwrap();
        assert_eq!(missing.context_window.unwrap().tokens, 128000);
    }
}

#[test]
fn provider_caps_remain_assumptions_and_choose_the_tighter_compatible_budget() {
    let mut snapshot = catalogue(
        r#"{"ollama":{"id":"ollama","models":{"model":{"id":"model","type":"chat","limit":{"context":65536,"input":32768,"output":8192},"api":{"ollama-chat":{}}}}}}"#,
    );
    snapshot.provider = Some(hints("model", 131072, Some(8192), Some(4096)));
    let provider = Provider::Ollama(Default::default());
    let resolved =
        limits::resolve(&provider, "model", &snapshot, 128000, ValueSource::Default).unwrap();
    let window = resolved.context_window.unwrap();
    assert_eq!(window.tokens, 4096);
    assert_eq!(window.source, WindowSource::ProviderObservation);
    assert_eq!(resolved.input_ceiling_tokens, Some(32768));
    assert_eq!(resolved.output_ceiling_tokens, Some(8192));
    assert!(resolved.fallback.is_none());
    assert!(
        resolved
            .diagnostics
            .contains(&Diagnostic::InputCeilingAboveContextWindow)
    );
    assert!(
        resolved
            .diagnostics
            .contains(&Diagnostic::OutputCeilingAboveContextWindow)
    );
    assert!(
        resolved
            .diagnostics
            .contains(&Diagnostic::ObservedContextDiffersFromConfigured)
    );
    snapshot.catalogue = None;
    snapshot.provider = Some(hints("model", 2048, None, None));
    let capped =
        limits::resolve(&provider, "model", &snapshot, 128000, ValueSource::Default).unwrap();
    assert_eq!(capped.context_window.unwrap().tokens, 2048);
    assert_eq!(capped.fallback.unwrap().tokens, 128000);
    let smaller = limits::resolve(&provider, "model", &snapshot, 1024, ValueSource::File).unwrap();
    assert_eq!(
        smaller.context_window.unwrap().source,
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
        assert_eq!(resolved.context_window.unwrap().tokens, 128000);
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
fn a_provider_observation_uses_the_same_sources_for_any_matching_connection() {
    let provider = Provider::OpenAi(Default::default());
    let record = CachedProviderMetadata::new(
        &provider,
        ProviderMetadata {
            model: "model".into(),
            observed_context_tokens: Some(4096),
            native_context_tokens: None,
            configured_context_tokens: None,
            tokenizer: None,
            capabilities: None,
        },
        100,
    )
    .unwrap();
    let snapshot = ModelMetadataSnapshot {
        provider: Some(Arc::new(record)),
        ..Default::default()
    };
    let limits =
        limits::resolve(&provider, "model", &snapshot, 128000, ValueSource::Default).unwrap();
    let window = limits.context_window.unwrap();
    assert_eq!(window.source, WindowSource::ProviderObservation);
    assert_eq!(window.tokens, 4096);
}

#[test]
fn mismatched_endpoints_supply_no_bounds_or_prices_and_deprecation_is_diagnostic() {
    let snapshot = catalogue(
        r#"{
        "openai":{"id":"openai","models":{
          "responses":{"id":"responses","type":"chat","api":{"responses":{}},"limit":{"input":8192},"cost":{"text":{"input":{"price":1}}}},
          "deprecated":{"id":"deprecated","type":"chat","api":{"chat-completions":{}},"limit":{"input":4096},"status":"deprecated"}
        }}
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
    assert_eq!(unsupported.context_window.unwrap().tokens, 128000);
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
            .contains(&Diagnostic::DeprecationNotice)
    );
    assert!(
        CachedMetadata::new(
            br#"{"openai":{"id":"openai","models":{"bad":{"id":"bad","type":"chat","limit":{"input":-1}}}}}"#.to_vec(),
            None,
            100
        )
        .is_err()
    );
}
