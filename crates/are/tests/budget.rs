use are::{
    budget::{self, OutputSource},
    limits::{self, ModelLimits},
};
use ethos_core::{
    ErrorCode,
    config::ValueSource,
    metadata::ModelMetadataSnapshot,
    metadata_cache::{CachedMetadata, provider::CachedProviderMetadata},
};
use ethos_domain::workspace::agent::AgentOptions;
use model_provider::{metadata::ProviderMetadata, provider::Provider};
use std::sync::Arc;

fn limits(
    input: Option<u64>,
    loaded: Option<u64>,
    output: Option<u64>,
    temperature: Option<bool>,
) -> ModelLimits {
    let document = serde_json::to_vec(&serde_json::json!({"ollama": {
        "id": "ollama",
        "models": {"model": {
            "id": "model", "type": "chat",
            "limit": {"input": input, "output": output},
            "capabilities": {"temperature": temperature},
            "api": {"ollama-chat": {}}
        }}
    }}))
    .unwrap();
    let metadata = ModelMetadataSnapshot {
        catalogue: Some(Arc::new(CachedMetadata::new(document, None, 100).unwrap())),
        provider: loaded.map(|tokens| {
            Arc::new(
                CachedProviderMetadata::new(
                    &Provider::Ollama(Default::default()),
                    ProviderMetadata {
                        model: "model".into(),
                        native_context_tokens: Some(131072),
                        configured_context_tokens: None,
                        observed_context_tokens: Some(tokens),
                        tokenizer: None,
                        capabilities: None,
                    },
                    100,
                )
                .unwrap(),
            )
        }),
        ..Default::default()
    };
    limits::resolve(
        &Provider::Ollama(Default::default()),
        "model",
        &metadata,
        128000,
        ValueSource::Default,
    )
    .unwrap()
}

#[test]
fn default_output_reserve_fits_small_loaded_contexts_and_known_output_ceilings() {
    let selected = limits(Some(32768), Some(4096), Some(8192), None);
    let budget = budget::resolve(
        &selected,
        &Default::default(),
        ["current instructions", "hello"],
    )
    .unwrap();
    assert_eq!(budget.output_tokens, 1024);
    assert_eq!(budget.preferred_output_tokens, 1024);
    assert_eq!(budget.output_source, OutputSource::Default);
    assert_eq!(budget.input_budget_tokens, 4096 - 1024 - 256);
    assert_eq!(budget.safety_margin_tokens, 256);
    assert_eq!(budget.estimator_name, "utf8_bytes");
    assert_eq!(budget.estimator_version, 1);
    let small_output = limits(Some(32768), None, Some(512), None);
    assert_eq!(
        budget::resolve(&small_output, &Default::default(), ["hello"])
            .unwrap()
            .output_tokens,
        512
    );
    let tight = limits(None, Some(1536), None, None);
    let required = "x".repeat(500);
    let capped = budget::resolve(&tight, &Default::default(), [required.as_str()]).unwrap();
    assert_eq!(capped.required_input_estimate, 508);
    assert_eq!(capped.output_tokens, 1536 - 256 - 508);
    assert_eq!(capped.input_budget_tokens, 508);
}

#[test]
fn input_ceilings_reserve_an_output_margin_without_becoming_total_windows() {
    let selected = limits(Some(2048), None, None, None);
    let budget = budget::resolve(&selected, &Default::default(), ["é你好🦫"]).unwrap();
    assert!(budget.limits.context_window.is_none());
    assert_eq!(budget.required_input_estimate, 20);
    assert_eq!(budget.input_budget_tokens, 768);
    assert_eq!(budget.check_input(["x".repeat(760).as_str()]).unwrap(), 768);
    assert_eq!(
        budget
            .check_input(["x".repeat(761).as_str()])
            .unwrap_err()
            .code,
        ErrorCode::ContextOverflow
    );
    let stored = serde_json::to_value(&budget).unwrap();
    assert_eq!(stored["estimator_name"], "utf8_bytes");
    assert_eq!(stored["output_source"], "default");
    assert!(stored["limits"]["catalogue_revision"].is_string());
}

#[test]
fn catalogue_window_and_input_ceiling_constrain_different_parts_of_the_request() {
    let mut selected = limits(Some(2048), None, Some(1024), None);
    selected.context_window = Some(are::limits::ContextWindow {
        tokens: 4096,
        source: are::limits::WindowSource::Catalogue,
    });
    let text = "x".repeat(2040);
    let budget = budget::resolve(&selected, &Default::default(), [text.as_str()]).unwrap();
    assert_eq!(budget.input_budget_tokens, 2048);
    assert_eq!(budget.output_tokens, 1024);
    assert_eq!(budget.required_input_estimate, 2048);

    let too_large = "x".repeat(2041);
    assert_eq!(
        budget::resolve(&selected, &Default::default(), [too_large.as_str()])
            .unwrap_err()
            .code,
        ErrorCode::ContextOverflow
    );

    selected.context_window.as_mut().unwrap().tokens = 2800;
    let budget = budget::resolve(&selected, &Default::default(), ["hello"]).unwrap();
    assert_eq!(budget.input_budget_tokens, 1520);
}

#[test]
fn explicit_settings_are_validated_without_clipping_or_guessing_unknown_support() {
    let selected = limits(Some(32768), Some(4096), Some(2048), Some(false));
    let options = AgentOptions {
        max_output_tokens: Some(512),
        ..Default::default()
    };
    let budget = budget::resolve(&selected, &options, ["hello"]).unwrap();
    assert_eq!(budget.output_tokens, 512);
    assert_eq!(budget.output_source, OutputSource::Agent);
    assert_eq!(budget.summary_input_slack(), 0);
    for options in [
        AgentOptions {
            max_output_tokens: Some(2049),
            ..Default::default()
        },
        AgentOptions {
            temperature: Some(0.5),
            ..Default::default()
        },
        AgentOptions {
            max_output_tokens: Some(0),
            ..Default::default()
        },
    ] {
        assert_eq!(
            budget::resolve(&selected, &options, ["hello"])
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
    }
    let unknown = limits(None, None, None, None);
    assert!(
        budget::resolve(
            &unknown,
            &AgentOptions {
                temperature: Some(0.5),
                ..Default::default()
            },
            ["hello"]
        )
        .is_ok()
    );
    let tight = limits(None, Some(1536), None, None);
    let required = "x".repeat(500);
    assert_eq!(
        budget::resolve(
            &tight,
            &AgentOptions {
                max_output_tokens: Some(1024),
                ..Default::default()
            },
            [required.as_str()]
        )
        .unwrap_err()
        .code,
        ErrorCode::ContextOverflow
    );
}

#[test]
fn oversized_mandatory_text_and_context_downgrades_fail_without_changing_snapshots() {
    let selected = limits(None, Some(4096), None, None);
    let required = "你".repeat(200);
    let prepared = budget::resolve(&selected, &Default::default(), [required.as_str()]).unwrap();
    assert_eq!(prepared.required_input_estimate, 608);
    let downgraded = limits(None, Some(600), None, None);
    assert_eq!(
        budget::resolve(&downgraded, &Default::default(), [required.as_str()])
            .unwrap_err()
            .code,
        ErrorCode::ContextOverflow
    );
    assert_eq!(prepared.limits.context_window.unwrap().tokens, 4096);
    assert_eq!(required, "你".repeat(200));
    let tiny = limits(None, Some(255), None, None);
    assert_eq!(
        budget::resolve(&tiny, &Default::default(), ["hello"])
            .unwrap_err()
            .code,
        ErrorCode::ContextOverflow
    );
    let huge = limits(Some(u64::MAX), None, None, None);
    let budget = budget::resolve(&huge, &Default::default(), ["hello"]).unwrap();
    assert_eq!(budget.input_budget_tokens, u64::MAX - 1280);
}

#[test]
fn budget_reuses_the_injected_estimator_for_the_final_check() {
    struct Words;
    impl context::TokenEstimate for Words {
        fn estimate_message(&self, text: &str) -> u64 {
            text.split_whitespace().count() as u64
        }
        fn estimate_exchange(&self, _: &context::Exchange<'_>) -> u64 {
            unreachable!()
        }
        fn estimate_receipt(&self, _: &context::ToolReceipt<'_>) -> u64 {
            unreachable!()
        }
        fn name(&self) -> &'static str {
            "words"
        }
        fn version(&self) -> u32 {
            7
        }
    }
    let selected = limits(Some(4096), None, None, None);
    let budget = budget::resolve_with(Words, &selected, &Default::default(), ["hello 🦫"]).unwrap();
    assert_eq!(budget.required_input_estimate, 2);
    assert_eq!(budget.check_input(["a b", "c d"]).unwrap(), 4);
    let stored = serde_json::to_value(&budget).unwrap();
    assert_eq!(stored["estimator_name"], "words");
    assert_eq!(stored["estimator_version"], 7);
    assert!(stored.get("estimator").is_none());
}

#[test]
fn summary_reserve_can_only_use_remaining_input_headroom() {
    for (ceiling, slack) in [(800, 32), (512, 0)] {
        let selected = limits(Some(ceiling), Some(2048), None, None);
        let budget = budget::resolve(&selected, &Default::default(), ["hello"]).unwrap();
        assert_eq!(budget.summary_input_slack(), slack);
    }
}

#[test]
fn qwen_template_prefix_is_charged_once_and_discovery_failure_restores_fallback() {
    let provider = Provider::Ollama(Default::default());
    let model = "qwen3:4b";
    let record = CachedProviderMetadata::new(
        &provider,
        ProviderMetadata {
            model: model.into(),
            native_context_tokens: Some(308),
            configured_context_tokens: None,
            observed_context_tokens: None,
            tokenizer: Some(model_provider::tokens::ChatTokenizer::Qwen3Ollama),
            capabilities: None,
        },
        100,
    )
    .unwrap();
    let mut snapshot = ModelMetadataSnapshot {
        provider: Some(Arc::new(record)),
        ..Default::default()
    };
    let resolve = |snapshot: &ModelMetadataSnapshot| {
        limits::resolve(&provider, model, snapshot, 128000, ValueSource::Default).unwrap()
    };
    let messages = ["You are helpful.", "Hello"];
    let budget = budget::resolve(&resolve(&snapshot), &AgentOptions::default(), messages).unwrap();
    assert_eq!(budget.estimator_name, "qwen3_ollama_chat");
    assert_eq!(budget.required_input_estimate, 20);
    assert_eq!(budget.output_tokens, 32);
    assert_eq!(budget.check_input(messages).unwrap(), 20);
    assert!(
        budget
            .check_input(["You are helpful.", "Hello world"])
            .is_err()
    );

    snapshot.discovery_error = Some(ErrorCode::Unavailable);
    let fallback =
        budget::resolve(&resolve(&snapshot), &AgentOptions::default(), messages).unwrap();
    assert_eq!(fallback.estimator_name, "utf8_bytes");
    assert_eq!(budget.check_input(messages).unwrap(), 20);
}
