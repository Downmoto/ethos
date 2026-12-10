use are::prepare_agent;
use ethos_core::{
    ErrorCode, config,
    home::{Home, Source},
    provider_credentials,
};
use ethos_domain::workspace::{
    WorkspaceId,
    agent::{AgentSpec, ModelReference},
    owner::WorkspaceOwner,
};
use std::fs;

#[test]
fn preparation_resolves_built_ins_requires_keys_and_preserves_snapshots() {
    let home = Home {
        path: std::env::temp_dir().join(format!("ethos-prepare-{}", WorkspaceId::generate())),
        source: Source::Argument,
    };
    home.initialise().unwrap();
    let _lock = home.lock().unwrap();
    let config = config::load(&home.config_path()).unwrap();
    let mut workspace = WorkspaceOwner::create(&home.workspaces_path(), "Research").unwrap();
    let definition = workspace
        .create_agent(AgentSpec {
            name: "Assistant".into(),
            model: ModelReference {
                provider: "openai".into(),
                name: "same-model".into(),
            },
            options: Default::default(),
            capabilities: vec![],
        })
        .unwrap();
    assert_eq!(
        prepare_agent(&home, &config, definition.clone())
            .err()
            .unwrap()
            .code,
        ErrorCode::ProviderCredentialMissing
    );
    provider_credentials::set(&home, "openai", b"test-private-key").unwrap();
    let prepared = prepare_agent(&home, &config, definition.clone()).unwrap();
    assert_eq!(prepared.definition, definition);
    assert_eq!(
        prepared.provider,
        config.provider(config::ProviderId::OpenAi)
    );
    provider_credentials::remove(&home, "openai").unwrap();
    assert_eq!(prepared.credential.unwrap().as_bytes(), b"test-private-key");
    assert_eq!(
        prepare_agent(&home, &config, definition.clone())
            .err()
            .unwrap()
            .code,
        ErrorCode::ProviderCredentialMissing
    );
    let mut local = definition.clone();
    local.spec.model.provider = "ollama".into();
    let prepared = prepare_agent(&home, &config, local).unwrap();
    assert_eq!(
        prepared.provider,
        config.provider(config::ProviderId::Ollama)
    );
    assert!(prepared.credential.is_none());
    let mut invalid = definition.clone();
    invalid.spec.capabilities.push("future".into());
    assert_eq!(
        prepare_agent(&home, &config, invalid).err().unwrap().code,
        ErrorCode::InvalidRequest
    );
    let mut invalid = definition;
    invalid.spec.model.provider = "unknown".into();
    assert_eq!(
        prepare_agent(&home, &config, invalid).err().unwrap().code,
        ErrorCode::InvalidRequest
    );
    workspace.close().unwrap();
    fs::remove_dir_all(home.path).unwrap();
}
