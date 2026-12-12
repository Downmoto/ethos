use model_provider::metadata::Metadata;

#[test]
fn reads_provider_records_without_a_built_in_provider() {
    let catalogue = Metadata::parse(include_bytes!("fixtures/models-dev-sample.json")).unwrap();
    let openai = catalogue.find("openai", "gpt-4o").unwrap();
    assert_eq!(openai.limits.context, Some(128_000));
    assert_eq!(openai.limits.input, None);
    assert_eq!(openai.limits.output, Some(16_384));
    assert!(openai.capabilities.tools.as_ref().unwrap().supported);
    assert_eq!(openai.prices["text"]["input"]["price"], 2.5);
    assert_eq!(openai.prices["multipliers"][0]["factor"]["text"], 1.7);
    assert!(catalogue.find("openai", "embedding").is_none());
    let relay = catalogue.find("example-host", "lab/model:tag").unwrap();
    assert_eq!(relay.canonical_id.as_deref(), Some("lab/model"));
    assert_eq!(relay.limits.context, None);
    assert_eq!(relay.limits.input, Some(2048));
    assert!(catalogue.find("example-host", "lab/model").is_none());
}

#[test]
fn rejects_ambiguous_identity_and_invalid_budget_fields() {
    for malformed in [
        r#"{"host":{"id":"other","models":{}}}"#,
        r#"{"host":{"id":"host","models":{"model":{"id":"other","type":"chat"}}}}"#,
        r#"{"host":{"id":"host","models":{}},"host":{"id":"host","models":{}}}"#,
        r#"{"host":{"id":"host","models":{"m":{"id":"m","type":"chat"},"m":{"id":"m","type":"chat"}}}}"#,
        r#"{"host":{"id":"host","models":{"m":{"id":"m","type":"chat","limit":{"context":-1}}}}}"#,
        r#"{"host":{"id":"host","models":{"m":{"id":"m","type":"chat","cost":{"text":{"input":{"price":-1}}}}}}}"#,
    ] {
        assert!(
            Metadata::parse(malformed.as_bytes()).is_err(),
            "{malformed}"
        );
    }
}

#[test]
#[ignore = "requires a local copy of the published Models.dev v2 catalogue"]
fn reads_the_published_catalogue() {
    let path = std::env::var_os("ETHOS_MODELS_DEV_FIXTURE").unwrap();
    let catalogue = Metadata::parse(&std::fs::read(path).unwrap()).unwrap();
    let model = catalogue.find("openai", "gpt-4o").unwrap();
    assert!(model.limits.context.is_some());
    assert!(
        model
            .protocols
            .iter()
            .any(|protocol| protocol == "chat-completions")
    );
}
