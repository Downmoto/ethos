//! Agent Runtime Engine: durable turns and provider-call orchestration.
//!
//! The ARE owns admission, session concurrency, durable transitions, and typed
//! middleware boundaries. Provider work and live subscribers run outside the
//! workspace database worker. Runtime implementation follows durable storage
//! and the context manager in the milestone sequence.

use ethos_core::{
    Error, ErrorCode,
    config::ResolvedConfig,
    home::Home,
    metadata::{MetadataClient, ModelMetadataSnapshot},
    provider_credentials::{self, Credential},
};
use ethos_domain::workspace::agent::AgentDefinition;
use model_provider::provider::Provider;

pub mod budget;
pub mod limits;
pub mod pipeline;

/// Validated definition and instance configuration captured before admission.
/// Deliberately omits Debug because it owns a credential snapshot.
pub struct PreparedAgent {
    pub definition: AgentDefinition,
    pub provider: Provider,
    pub model_name: String,
    pub credential: Option<Credential>,
    /// Metadata for this preparation; subsequent provider requests resolve anew.
    pub metadata: ModelMetadataSnapshot,
    /// Bounds captured from this preparation's metadata and configuration.
    pub limits: limits::ModelLimits,
}

/// Resolves an agent under instance ownership. This performs no durable admission
/// or generation call. Discovery runs through the metadata coordinator outside
/// workspace work; failed discovery retains cached or empty metadata for budgeting.
pub async fn prepare_agent(
    home: &Home,
    config: &ResolvedConfig,
    definition: AgentDefinition,
    metadata: &MetadataClient,
) -> Result<PreparedAgent, Error> {
    definition.spec.validate()?;
    let (id, model_name) = definition.selected_model()?;
    let model_name = model_name.to_owned();
    let provider = config.config.provider(id);
    let credential_home = Home {
        path: home.path.clone(),
        source: home.source,
    };
    let credential_provider = provider.clone();
    let credential = tokio::task::spawn_blocking(move || {
        provider_credentials::for_provider(&credential_home, &credential_provider)
    })
    .await
    .map_err(|_| Error::new(ErrorCode::Unavailable, "provider credential capture failed"))??;
    let discovery_key = if id == model_provider::provider::ProviderId::Ollama {
        credential.clone()
    } else {
        None
    };
    let metadata = metadata
        .resolve(provider.clone(), model_name.clone(), discovery_key)
        .await?;
    let limits = limits::resolve(
        &provider,
        &model_name,
        &metadata,
        config.config.are.fallback_context_tokens,
        config.are_fallback_source,
    )?;
    budget::validate_options(&limits, &definition.spec.options)?;
    Ok(PreparedAgent {
        definition,
        provider,
        model_name,
        credential,
        metadata,
        limits,
    })
}
