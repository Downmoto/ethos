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
use model_provider::profile::ProviderProfile;

/// Validated definition and instance configuration captured before admission.
/// Deliberately omits Debug because it owns a credential snapshot.
pub struct PreparedAgent {
    pub definition: AgentDefinition,
    pub provider: ProviderProfile,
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
    let provider = definition.spec.model.resolve_provider(config)?.clone();
    let credential = provider_credentials::for_profile(home, &provider)?;
    Ok(PreparedAgent {
        definition,
        provider,
        credential,
    })
}
