use model_provider::{metadata::Metadata, provider::ProviderId};

// Fixtures downloaded separately from:
// https://raw.githubusercontent.com/BerriAI/litellm/3df52807dd44fbbd37f3faf129c94dc7c8b0d913/model_prices_and_context_window.json
// The small fixture contains selected, unmodified records from that revision.
// Keep fixtures and their adjacent LITELLM-LICENSE together. Tests never fetch them.
#[test]
fn normalises_representative_litellm_records() {
    let metadata = Metadata::parse(include_bytes!("fixtures/litellm-sample.json")).unwrap();
    assert_eq!(metadata.models.len(), 3);
    assert_representative_models(&metadata);
}

// Run with: cargo test -p model_provider --test litellm -- --ignored
#[test]
#[ignore = "requires the separately downloaded, locally ignored full LiteLLM document"]
fn normalises_cached_full_litellm_document() {
    let document = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/model_prices_and_context_window.json"
    ))
    .expect("download the full LiteLLM JSON to tests/fixtures/model_prices_and_context_window.json before running this ignored test; see the source URL above");
    let metadata = Metadata::parse(&document).expect("the cached upstream document must parse");
    assert_eq!(metadata.models.len(), 126);
    assert_representative_models(&metadata);
}

fn assert_representative_models(metadata: &Metadata) {
    let openai = metadata.find(ProviderId::OpenAi, "gpt-4o").unwrap();
    assert_eq!(openai.max_input_tokens, Some(128000));
    assert_eq!(openai.max_output_tokens, Some(16384));
    assert!(openai.capabilities["supports_function_calling"]);
    assert_eq!(openai.prices["input_cost_per_token"], 0.0000025);
    assert_eq!(openai.prices["input_cost_per_token_priority"], 0.00000425);
    assert_eq!(openai.prices["cache_read_input_token_cost"], 0.00000125);
    assert_eq!(
        openai.price_source.as_deref(),
        Some("https://developers.openai.com/api/docs/pricing")
    );

    let ollama = metadata.find(ProviderId::Ollama, "codegeex4").unwrap();
    assert_eq!(ollama.max_input_tokens, Some(32768));
    assert_eq!(ollama.max_output_tokens, Some(8192));
    assert!(!ollama.capabilities["supports_function_calling"]);
    assert_eq!(ollama.prices["input_cost_per_token"], 0.0);
    assert_eq!(ollama.prices["output_cost_per_token"], 0.0);
    assert!(metadata.find(ProviderId::Ollama, "codegemma").is_none());
    assert!(metadata.find(ProviderId::OpenAi, "codegeex4").is_none());
}
