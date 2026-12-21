//! Lifecycle ownership of the local HTTP listener.

mod routes;
mod stream_io;

use crate::workspace_service::WorkspaceHandle;
use ethos_core::{
    Error, ErrorCode,
    health::Health,
    lifecycle::{Service, ServiceSpec, StopOutcome},
    token::ActiveCredential,
};
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::sync::mpsc;
use std::time::Instant;
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
};

pub const NAME: &str = "api";

/// Lifecycle ownership of the bound local listener.
pub struct ApiService {
    address: SocketAddr,
    bind: Option<oneshot::Sender<(StdTcpListener, watch::Receiver<()>)>>,
    shutdown: Option<watch::Sender<()>>,
    finished: mpsc::Receiver<bool>,
}

impl ApiService {
    pub fn new(
        address: SocketAddr,
        health: Health,
        credential: ActiveCredential,
        workspaces: WorkspaceHandle,
        are: are::AreHandle,
    ) -> (Self, impl Future<Output = Result<(), Error>>) {
        let (bind, bound) = oneshot::channel();
        let (done, finished) = mpsc::channel();
        let service = Self {
            address,
            bind: Some(bind),
            shutdown: None,
            finished,
        };
        let server = async move {
            let (listener, shutdown) = bound
                .await
                .map_err(|_| Error::critical("API listener did not start"))?;
            let router = routes::router(health, workspaces, credential).layer(axum::Extension(are));
            let result = Self::serve(listener, router, shutdown).await;
            let _ = done.send(result.is_ok());
            result
        };
        (service, server)
    }
}

impl Service for ApiService {
    fn spec(&self) -> ServiceSpec {
        ServiceSpec {
            name: NAME,
            dependencies: &[crate::workspace_service::NAME, crate::are_service::NAME],
            critical: true,
        }
    }

    fn start(&mut self) -> Result<(), Error> {
        let listener = StdTcpListener::bind(self.address)
            .map_err(|error| Error::new(ErrorCode::Unavailable, format!("API bind: {error}")))?;
        listener.set_nonblocking(true).map_err(api_io)?;
        let (shutdown, signal) = watch::channel(());
        self.bind
            .take()
            .ok_or_else(|| Error::critical("API already started"))?
            .send((listener, signal))
            .map_err(|_| Error::critical("API task exited before binding"))?;
        self.shutdown = Some(shutdown);
        Ok(())
    }

    fn health(&self) -> Result<(), Error> {
        if self
            .shutdown
            .as_ref()
            .is_some_and(|signal| !signal.is_closed())
        {
            Ok(())
        } else {
            Err(Error::new(ErrorCode::Unavailable, "API listener is closed"))
        }
    }

    fn stop(&mut self, deadline: Instant) -> Result<StopOutcome, Error> {
        let Some(shutdown) = &self.shutdown else {
            return Ok(StopOutcome::Completed);
        };
        shutdown.send_replace(());
        match self
            .finished
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(true) => {
                self.shutdown.take();
                Ok(StopOutcome::Completed)
            }
            Ok(false) => Err(Error::new(ErrorCode::CriticalFailure, "API server failed")),
            Err(_) => {
                // The server may still own accepted requests and admission permits.
                eprintln!("deadline_expired: API requests did not drain before shutdown");
                std::process::exit(4);
            }
        }
    }
}

impl ApiService {
    async fn serve(
        listener: StdTcpListener,
        router: axum::Router,
        mut shutdown: watch::Receiver<()>,
    ) -> Result<(), Error> {
        let listener = TcpListener::from_std(listener).map_err(api_io)?;
        // One shutdown signal stops new requests and releases SSE followers.
        let server = axum::serve(
            stream_io::ApiListener(listener),
            router
                .layer(axum::Extension(shutdown.clone()))
                .into_make_service_with_connect_info::<stream_io::StreamDeadline>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown.changed().await;
        });
        #[cfg(feature = "test-fixtures")]
        if crate::fixtures::api_exit_armed() {
            tokio::select! {
                result = server => return result.map_err(api_io),
                _ = crate::fixtures::wait_api_exit() => {
                    return Err(Error::new(ErrorCode::CriticalFailure, "API listener fixture exited"));
                }
            }
        }
        server.await.map_err(api_io)
    }
}

fn api_io(error: std::io::Error) -> Error {
    Error::new(ErrorCode::CriticalFailure, format!("API listener: {error}"))
}
