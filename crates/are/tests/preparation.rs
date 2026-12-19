use are::prepare_agent;
use ethos_core::{
    ErrorCode, config,
    home::{Home, Source},
    metadata::{MetadataClient, MetadataRequest, ModelMetadataSnapshot},
    provider_credentials,
};
use ethos_domain::workspace::{WorkspaceId, agent::AgentSpec, owner::WorkspaceOwner};
use std::fs;

#[tokio::test]
async fn discovery_uses_the_preparations_credential_and_metadata_snapshot() {
    use ethos_core::metadata_cache::provider::CachedProviderMetadata;
    use model_provider::{metadata::ProviderMetadata, provider::Provider};
    use std::sync::Arc;
    let home = Home {
        path: std::env::temp_dir().join(format!("ethos-prepare-{}", WorkspaceId::generate())),
        source: Source::Argument,
    };
    home.initialise().unwrap();
    let _lock = home.lock().unwrap();
    let config = config::load_with_sources(&home.config_path()).unwrap();
    let mut workspace = WorkspaceOwner::create(&home.workspaces_path(), "one").unwrap();
    let definition = workspace
        .create_agent(AgentSpec {
            name: "local".into(),
            model: "ollama/namespace/model:tag".into(),
            options: Default::default(),
            capabilities: Vec::new(),
        })
        .unwrap();
    provider_credentials::set(&home, "ollama", b"first-token").unwrap();
    let record = Arc::new(
        CachedProviderMetadata::new(
            &config
                .config
                .provider(model_provider::provider::ProviderId::Ollama),
            ProviderMetadata {
                model: "namespace/model:tag".into(),
                native_context_tokens: Some(131072),
                configured_context_tokens: Some(8192),
                observed_context_tokens: Some(4096),
                capabilities: None,
            },
            100,
        )
        .unwrap(),
    );
    let (client, mut requests) = MetadataClient::channel();
    let (prepared, ()) = tokio::join!(
        prepare_agent(&home, &config, definition.clone(), &client),
        async {
            let MetadataRequest::Resolve {
                provider,
                model,
                credential,
                reply,
            } = requests.recv().await.unwrap()
            else {
                panic!("expected resolution");
            };
            assert_eq!(provider, Provider::Ollama(config.config.ollama.clone()));
            assert_eq!(model, "namespace/model:tag");
            assert_eq!(credential.unwrap().as_bytes(), b"first-token");
            provider_credentials::set(&home, "ollama", b"second-token").unwrap();
            assert!(
                reply
                    .send(Ok(ModelMetadataSnapshot {
                        provider: Some(Arc::clone(&record)),
                        ..Default::default()
                    }))
                    .is_ok()
            );
        }
    );
    let prepared = prepared.unwrap();
    assert_eq!(prepared.credential.unwrap().as_bytes(), b"first-token");
    assert!(Arc::ptr_eq(
        prepared.metadata.provider.as_ref().unwrap(),
        &record
    ));
    assert_eq!(
        provider_credentials::read(&home, "ollama")
            .unwrap()
            .unwrap()
            .as_bytes(),
        b"second-token"
    );
    let (closed, receiver) = MetadataClient::channel();
    drop(receiver);
    assert_eq!(
        prepare_agent(&home, &config, definition, &closed)
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::Unavailable
    );
    workspace.close().unwrap();
    fs::remove_dir_all(home.path).unwrap();
}

#[tokio::test]
async fn preparation_resolves_built_ins_requires_keys_and_preserves_snapshots() {
    let (metadata, mut requests) = MetadataClient::channel();
    let serving = tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            let MetadataRequest::Resolve {
                reply, credential, ..
            } = request
            else {
                panic!("expected model resolution");
            };
            assert!(credential.is_none());
            let _ = reply.send(Ok(ModelMetadataSnapshot::default()));
        }
    });
    let home = Home {
        path: std::env::temp_dir().join(format!("ethos-prepare-{}", WorkspaceId::generate())),
        source: Source::Argument,
    };
    home.initialise().unwrap();
    let _lock = home.lock().unwrap();
    let config = config::load_with_sources(&home.config_path()).unwrap();
    let mut workspace = WorkspaceOwner::create(&home.workspaces_path(), "Research").unwrap();
    let definition = workspace
        .create_agent(AgentSpec {
            name: "Assistant".into(),
            model: "openai/same-model".into(),
            options: Default::default(),
            capabilities: vec![],
        })
        .unwrap();
    assert_eq!(
        prepare_agent(&home, &config, definition.clone(), &metadata)
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::ProviderCredentialMissing
    );
    provider_credentials::set(&home, "openai", b"test-private-key").unwrap();
    let prepared = prepare_agent(&home, &config, definition.clone(), &metadata)
        .await
        .unwrap();
    assert_eq!(prepared.definition, definition);
    assert_eq!(
        prepared.provider,
        config.config.provider(config::ProviderId::OpenAi)
    );
    provider_credentials::remove(&home, "openai").unwrap();
    assert_eq!(prepared.credential.unwrap().as_bytes(), b"test-private-key");
    assert_eq!(
        prepare_agent(&home, &config, definition.clone(), &metadata)
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::ProviderCredentialMissing
    );
    let mut local = definition.clone();
    local.spec.model = "ollama/namespace/same-model:tag".into();
    let prepared = prepare_agent(&home, &config, local, &metadata)
        .await
        .unwrap();
    assert_eq!(
        prepared.provider,
        config.config.provider(config::ProviderId::Ollama)
    );
    assert!(prepared.credential.is_none());
    assert_eq!(prepared.model_name, "namespace/same-model:tag");
    let mut invalid = definition.clone();
    invalid.spec.capabilities.push("future".into());
    assert_eq!(
        prepare_agent(&home, &config, invalid, &metadata)
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::InvalidRequest
    );
    let mut invalid = definition;
    invalid.spec.model = "unknown/same-model".into();
    assert_eq!(
        prepare_agent(&home, &config, invalid, &metadata)
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::InvalidRequest
    );
    drop(metadata);
    serving.await.unwrap();
    workspace.close().unwrap();
    fs::remove_dir_all(home.path).unwrap();
}
