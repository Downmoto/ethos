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
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;
use tokio::{net::TcpListener, sync::Notify};

pub const NAME: &str = "api";

/// Lifecycle ownership of the bound local listener.
pub struct ApiService {
    address: SocketAddr,
    listener: Arc<Mutex<Option<StdTcpListener>>>,
    started: Arc<Notify>,
    shutdown: Arc<Notify>,
    finished: mpsc::Receiver<bool>,
}

/// Runs the HTTP server on the async runtime after lifecycle binding.
pub struct ApiHandle {
    listener: Arc<Mutex<Option<StdTcpListener>>>,
    started: Arc<Notify>,
    shutdown: Arc<Notify>,
    finished: mpsc::Sender<bool>,
    credential: ActiveCredential,
    workspaces: WorkspaceHandle,
    are: are::AreHandle,
}

impl ApiService {
    pub fn new(
        address: SocketAddr,
        credential: ActiveCredential,
        workspaces: WorkspaceHandle,
        are: are::AreHandle,
    ) -> (Self, ApiHandle) {
        let listener = Arc::new(Mutex::new(None));
        let started = Arc::new(Notify::new());
        let shutdown = Arc::new(Notify::new());
        let (sender, receiver) = mpsc::channel();
        (
            Self {
                address,
                listener: Arc::clone(&listener),
                started: Arc::clone(&started),
                shutdown: Arc::clone(&shutdown),
                finished: receiver,
            },
            ApiHandle {
                listener,
                started,
                shutdown,
                finished: sender,
                credential,
                workspaces,
                are,
            },
        )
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
        *self.listener.lock().unwrap() = Some(listener);
        self.started.notify_one();
        Ok(())
    }

    fn recover(&mut self) -> Result<(), Error> {
        Ok(())
    }

    fn health(&self) -> Result<(), Error> {
        if self.listener.lock().unwrap().is_some() {
            Ok(())
        } else {
            Err(Error::new(ErrorCode::Unavailable, "API listener is closed"))
        }
    }

    fn stop(&mut self, deadline: Instant) -> Result<StopOutcome, Error> {
        if self.listener.lock().unwrap().is_none() {
            return Ok(StopOutcome::Completed);
        }
        self.shutdown.notify_one();
        match self
            .finished
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(true) => {
                self.listener.lock().unwrap().take();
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

impl ApiHandle {
    pub async fn serve(self, health: Health) -> Result<(), Error> {
        let result = self.serve_inner(health).await;
        let _ = self.finished.send(result.is_ok());
        result
    }

    async fn serve_inner(&self, health: Health) -> Result<(), Error> {
        self.started.notified().await;
        let listener = self
            .listener
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(|| Error::new(ErrorCode::CriticalFailure, "API listener did not start"))?
            .try_clone()
            .map_err(api_io)?;
        let listener = TcpListener::from_std(listener).map_err(api_io)?;
        let shutdown = Arc::clone(&self.shutdown);
        // API shutdown precedes ARE drain. Release followers before waiting for HTTP.
        let (stop_streams, streams) = tokio::sync::watch::channel(());
        let server = axum::serve(
            stream_io::ApiListener(listener),
            routes::router(health, self.workspaces.clone(), self.credential.clone())
                .layer(axum::Extension(self.are.clone()))
                .layer(axum::Extension(streams))
                .into_make_service_with_connect_info::<stream_io::StreamDeadline>(),
        )
        .with_graceful_shutdown(async move {
            shutdown.notified().await;
            drop(stop_streams);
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
