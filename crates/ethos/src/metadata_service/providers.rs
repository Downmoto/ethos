//! Saved-model discovery through the metadata coordinator, outside workspace work.

use super::{MetadataHandle, worker_error};
use crate::workspace_service::WorkspaceHandle;
use ethos_core::{
    Error, ErrorCode,
    home::{Home, Source},
    metadata::ModelMetadataSnapshot,
    metadata_cache::provider::{self as cache, CachedProviderMetadata},
    provider_credentials,
};
use model_provider::provider::{OllamaProvider, Provider, ProviderId};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

pub(super) struct ProviderSnapshot {
    pub source: String,
    pub cached: Option<Arc<CachedProviderMetadata>>,
    pub failure: Option<ErrorCode>,
}

enum CredentialSource {
    Stored,
    Captured(Option<provider_credentials::Credential>),
}

#[derive(Clone)]
pub(super) struct Discovery {
    pub home: PathBuf,
    pub ollama: OllamaProvider,
    pub workspaces: WorkspaceHandle,
}

impl Discovery {
    pub async fn resolve(
        &self,
        snapshot: &MetadataHandle,
        provider: Provider,
        model: String,
        credential: Option<provider_credentials::Credential>,
        cancel: watch::Receiver<bool>,
        deadline: Instant,
    ) -> Result<ModelMetadataSnapshot, Error> {
        provider
            .validate()
            .map_err(|error| Error::new(ErrorCode::InvalidConfig, error.message))?;
        if model.trim().is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "model name must not be empty",
            ));
        }
        let mut provider_record = None;
        let mut discovery_error = None;
        if let Provider::Ollama(ollama) = provider {
            let source = Provider::Ollama(ollama.clone())
                .url()
                .map_err(|_| worker_error())?
                .to_string();
            let seen = snapshot
                .state
                .lock()
                .unwrap()
                .providers
                .get(&model)
                .is_some_and(|record| record.source == source);
            if !seen {
                let selected = Self {
                    ollama,
                    ..self.clone()
                };
                if let Err(error) = selected
                    .refresh_model(
                        snapshot,
                        &model,
                        CredentialSource::Captured(credential),
                        cancel,
                        deadline,
                    )
                    .await
                {
                    snapshot
                        .state
                        .lock()
                        .unwrap()
                        .providers
                        .entry(model.clone())
                        .or_insert(ProviderSnapshot {
                            source,
                            cached: None,
                            failure: None,
                        })
                        .failure = Some(error.code);
                }
            }
            if let Some(record) = snapshot.state.lock().unwrap().providers.get(&model) {
                provider_record = record.cached.clone();
                discovery_error = record.failure;
            }
        }
        let state = snapshot.state.lock().unwrap();
        Ok(ModelMetadataSnapshot {
            catalogue: state.cached.clone(),
            catalogue_error: state.failure,
            provider: provider_record,
            discovery_error,
        })
    }

    async fn saved_models(&self) -> Result<(BTreeSet<String>, bool), Error> {
        let mut models = BTreeSet::new();
        let mut failed = false;
        for workspace in self.workspaces.list()? {
            let Some(cell) = workspace.cell else {
                continue;
            };
            let agents = match cell.run(|owner| owner.agents()).await {
                Ok(agents) => agents,
                Err(error) => {
                    failed = true;
                    tracing::warn!(workspace_id = %workspace.id, code = %error.code, "saved models could not be read");
                    continue;
                }
            };
            for agent in agents.items {
                if let Ok((ProviderId::Ollama, model)) = agent.spec.selected_model() {
                    models.insert(model.to_owned());
                }
            }
        }
        Ok((models, failed))
    }

    pub async fn refresh_saved(
        &self,
        snapshot: &MetadataHandle,
        mut cancel: watch::Receiver<bool>,
        deadline: Instant,
    ) -> Result<(), Error> {
        if *cancel.borrow() {
            return Err(worker_error());
        }
        let (models, mut failed) = tokio::select! {
            biased;
            _ = cancel.changed() => return Err(worker_error()),
            result = tokio::time::timeout_at(deadline.into(), self.saved_models()) => result.map_err(|_| worker_error())??,
        };
        let source = Provider::Ollama(self.ollama.clone())
            .url()
            .map_err(|_| worker_error())?
            .to_string();
        // Removed references stop contributing health warnings; files remain cached.
        if !failed {
            snapshot
                .state
                .lock()
                .unwrap()
                .providers
                .retain(|name, _| models.contains(name));
        }
        for model in models {
            if Instant::now() >= deadline || *cancel.borrow() {
                failed = true;
                break;
            }
            let result = self
                .refresh_model(
                    snapshot,
                    &model,
                    CredentialSource::Stored,
                    cancel.clone(),
                    deadline,
                )
                .await;
            if let Err(error) = result {
                failed = true;
                tracing::warn!(code = %error.code, "saved model discovery failed; cached metadata retained");
                snapshot
                    .state
                    .lock()
                    .unwrap()
                    .providers
                    .entry(model)
                    .or_insert(ProviderSnapshot {
                        source: source.clone(),
                        cached: None,
                        failure: None,
                    })
                    .failure = Some(error.code);
            }
            if *cancel.borrow() {
                break;
            }
        }
        if failed {
            Err(Error::new(
                ErrorCode::Unavailable,
                "one or more saved model discoveries failed",
            ))
        } else {
            Ok(())
        }
    }

    async fn refresh_model(
        &self,
        snapshot: &MetadataHandle,
        model: &str,
        key: CredentialSource,
        mut cancel: watch::Receiver<bool>,
        deadline: Instant,
    ) -> Result<(), Error> {
        let home = self.home.clone();
        let provider = Provider::Ollama(self.ollama.clone());
        let source = provider.url().map_err(|_| worker_error())?.to_string();
        {
            let mut state = snapshot.state.lock().unwrap();
            if state
                .providers
                .get(model)
                .is_some_and(|record| record.source != source)
            {
                state.providers.remove(model);
            }
        }
        let name = model.to_owned();
        let loaded = tokio::task::spawn_blocking(move || {
            cache::load(
                &Home {
                    path: home,
                    source: Source::Argument,
                },
                &provider,
                &name,
            )
        })
        .await
        .map_err(|_| worker_error())?;
        match loaded {
            Ok(Some(cached)) => {
                snapshot.state.lock().unwrap().providers.insert(
                    model.to_owned(),
                    ProviderSnapshot {
                        source: cached.source().to_owned(),
                        cached: Some(Arc::new(cached)),
                        failure: None,
                    },
                );
            }
            Ok(None) => (),
            Err(error) => {
                tracing::warn!(code = %error.code, "saved model cache could not be loaded");
            }
        }
        if *cancel.borrow() || Instant::now() >= deadline {
            return Err(worker_error());
        }
        let credential = match key {
            CredentialSource::Captured(credential) => credential,
            CredentialSource::Stored => {
                let home = self.home.clone();
                tokio::task::spawn_blocking(move || {
                    provider_credentials::read(
                        &Home {
                            path: home,
                            source: Source::Argument,
                        },
                        "ollama",
                    )
                })
                .await
                .map_err(|_| worker_error())??
            }
        };
        #[cfg(not(feature = "test-fixtures"))]
        let discovery = self.ollama.discover(
            model,
            credential.as_ref().map(|credential| credential.as_bytes()),
        );
        #[cfg(feature = "test-fixtures")]
        let discovery = crate::fixtures::ollama_discovery(
            &self.ollama,
            model,
            credential.as_ref().map(|credential| credential.as_bytes()),
        );
        let metadata = tokio::select! {
            biased;
            _ = cancel.changed() => return Err(worker_error()),
            result = tokio::time::timeout_at(deadline.into(), discovery) => result.map_err(|_| worker_error())?.map_err(|error| Error::new(ErrorCode::Unavailable, error.message))?,
        };
        let home = self.home.clone();
        let provider = self.ollama.clone();
        let cached = tokio::task::spawn_blocking(move || {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| worker_error())?
                .as_secs();
            let candidate = CachedProviderMetadata::new(&provider, metadata, now)?;
            cache::save(
                &Home {
                    path: home,
                    source: Source::Argument,
                },
                &candidate,
            )?;
            Ok::<_, Error>(candidate)
        })
        .await
        .map_err(|_| worker_error())??;
        snapshot.state.lock().unwrap().providers.insert(
            model.to_owned(),
            ProviderSnapshot {
                source: cached.source().to_owned(),
                cached: Some(Arc::new(cached)),
                failure: None,
            },
        );
        Ok(())
    }
}
