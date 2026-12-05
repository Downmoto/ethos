//! Local HTTP listener and the authenticated health endpoint.

use axum::{
    Json, Router,
    extract::{Request, State},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use ethos_core::{
    Error, ErrorCode,
    health::Health,
    lifecycle::{Service, ServiceSpec, StopOutcome},
    token::ActiveCredential,
};
use serde_json::json;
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
}

impl ApiService {
    pub fn new(address: SocketAddr, credential: ActiveCredential) -> (Self, ApiHandle) {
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
            },
        )
    }
}

impl Service for ApiService {
    fn spec(&self) -> ServiceSpec {
        ServiceSpec {
            name: NAME,
            dependencies: &[crate::workspace_service::NAME],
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
        axum::serve(listener, router(health, self.credential.clone()))
            .with_graceful_shutdown(async move { shutdown.notified().await })
            .await
            .map_err(api_io)
    }
}

fn router(health: Health, credential: ActiveCredential) -> Router {
    Router::new()
        .route("/v1/health", get(health_route))
        .fallback(|| async { api_error(StatusCode::NOT_FOUND, "not_found") })
        .method_not_allowed_fallback(|| async {
            api_error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed")
        })
        .layer(middleware::from_fn_with_state(credential, authenticate))
        .with_state(health)
}

async fn health_route(State(health): State<Health>) -> Json<serde_json::Value> {
    Json(json!({"api_version": 1, "status": health.status()}))
}

async fn authenticate(
    State(credential): State<ActiveCredential>,
    request: Request,
    next: Next,
) -> Response {
    let mut headers = request.headers().get_all(AUTHORIZATION).iter();
    let token = headers
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if headers.next().is_none() && token.is_some_and(|token| credential.accepts(token)) {
        next.run(request).await
    } else {
        api_error(StatusCode::UNAUTHORIZED, "unauthorized")
    }
}

fn api_error(status: StatusCode, code: &'static str) -> Response {
    (
        status,
        Json(json!({"error": {"code": code, "message": code}})),
    )
        .into_response()
}

fn api_io(error: std::io::Error) -> Error {
    Error::new(ErrorCode::CriticalFailure, format!("API listener: {error}"))
}
