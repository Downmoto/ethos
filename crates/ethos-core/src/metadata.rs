//! In-process requests to the daemon-owned metadata coordinator.

use crate::{
    Error, ErrorCode,
    metadata_cache::{CachedMetadata, provider::CachedProviderMetadata},
    provider_credentials::Credential,
};
use model_provider::provider::Provider;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

/// One preparation retains these immutable records across later refreshes.
#[derive(Clone, Default)]
pub struct ModelMetadataSnapshot {
    pub catalogue: Option<Arc<CachedMetadata>>,
    pub catalogue_error: Option<ErrorCode>,
    pub provider: Option<Arc<CachedProviderMetadata>>,
    pub discovery_error: Option<ErrorCode>,
}

/// Private-instance work. Deliberately omits Debug because Resolve owns a key.
pub enum MetadataRequest {
    Refresh(oneshot::Sender<Result<(), Error>>),
    Resolve {
        provider: Provider,
        model: String,
        credential: Option<Credential>,
        reply: oneshot::Sender<Result<ModelMetadataSnapshot, Error>>,
    },
}

#[derive(Clone)]
pub struct MetadataClient(mpsc::Sender<MetadataRequest>);

fn unavailable() -> Error {
    Error::new(
        ErrorCode::Unavailable,
        "model metadata coordinator is unavailable",
    )
}

impl MetadataClient {
    /// The lifecycle owner runs the receiver and drains accepted work before stop.
    pub fn channel() -> (Self, mpsc::Receiver<MetadataRequest>) {
        let (sender, receiver) = mpsc::channel(1);
        (Self(sender), receiver)
    }

    pub async fn refresh(&self) -> Result<(), Error> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(MetadataRequest::Refresh(reply))
            .await
            .map_err(|_| unavailable())?;
        result.await.map_err(|_| unavailable())?
    }

    pub async fn resolve(
        &self,
        provider: Provider,
        model: String,
        credential: Option<&Credential>,
    ) -> Result<ModelMetadataSnapshot, Error> {
        let credential = provider.discovery().and(credential).cloned();
        let (reply, result) = oneshot::channel();
        self.0
            .send(MetadataRequest::Resolve {
                provider,
                model,
                credential,
                reply,
            })
            .await
            .map_err(|_| unavailable())?;
        result.await.map_err(|_| unavailable())?
    }
}
