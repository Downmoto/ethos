//! Agent Runtime Engine: durable turns and provider-call orchestration.
//!
//! The ARE owns admission, session concurrency, durable transitions, and typed
//! middleware boundaries. Provider work and live subscribers run outside the
//! workspace database worker. Runtime implementation follows durable storage
//! and the context manager in the milestone sequence.

use ethos_core::{
    Error,
    config::Config,
    home::Home,
    provider_credentials::{self, Credential},
};
use ethos_domain::workspace::agent::AgentDefinition;
use model_provider::provider::Provider;

/// Validated definition and instance configuration captured before admission.
/// Deliberately omits Debug because it owns a credential snapshot.
pub struct PreparedAgent {
    pub definition: AgentDefinition,
    pub provider: Provider,
    pub model_name: String,
    pub credential: Option<Credential>,
}

/// Resolves an agent under instance ownership. This performs no durable admission
/// or provider call. Model-specific settings and limits join this step in slice 2.
pub fn prepare_agent(
    home: &Home,
    config: &Config,
    definition: AgentDefinition,
) -> Result<PreparedAgent, Error> {
    definition.spec.validate()?;
    let (id, model_name) = definition.spec.selected_model()?;
    let model_name = model_name.to_owned();
    let provider = config.provider(id);
    let credential = provider_credentials::for_provider(home, &provider)?;
    Ok(PreparedAgent {
        definition,
        provider,
        model_name,
        credential,
    })
}
