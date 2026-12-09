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
fn preparation_resolves_profiles_requires_keys_and_preserves_snapshots() {
    let home = Home {
        path: std::env::temp_dir().join(format!("ethos-prepare-{}", WorkspaceId::generate())),
        source: Source::Argument,
    };
    home.initialise().unwrap();
    let _lock = home.lock().unwrap();
    fs::write(home.config_path(), format!("{}\n[[providers]]\nid='remote'\nkind='openai_chat'\nbase_url='https://provider.example/v1'\nauth='bearer'\nmetadata='none'\ntimeout_seconds=30\n[[providers]]\nid='local'\nkind='openai_chat'\nbase_url='http://127.0.0.1:11434/v1'\nauth='none'\nmetadata='ollama'\ntimeout_seconds=30\n", config::INITIAL)).unwrap();
    let config = config::load(&home.config_path()).unwrap();
    let mut workspace = WorkspaceOwner::create(&home.workspaces_path(), "Research").unwrap();
    let definition = workspace
        .create_agent(AgentSpec {
            name: "Assistant".into(),
            model: ModelReference {
                provider: "remote".into(),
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
    provider_credentials::set(&home, "remote", b"test-private-key").unwrap();
    let prepared = prepare_agent(&home, &config, definition.clone()).unwrap();
    assert_eq!(prepared.definition, definition);
    assert_eq!(prepared.provider, config.providers[0]);
    provider_credentials::remove(&home, "remote").unwrap();
    assert_eq!(prepared.credential.unwrap().as_bytes(), b"test-private-key");
    assert_eq!(
        prepare_agent(&home, &config, definition.clone())
            .err()
            .unwrap()
            .code,
        ErrorCode::ProviderCredentialMissing
    );
    let mut local = definition.clone();
    local.spec.model.provider = "local".into();
    let prepared = prepare_agent(&home, &config, local).unwrap();
    assert_eq!(prepared.provider, config.providers[1]);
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
