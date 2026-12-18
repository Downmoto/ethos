//! Private, versioned administration protocol over the instance Unix socket.

mod client;

pub use client::request;

use crate::metadata_service::MetadataHandle;
use ethos_core::{
    Error, ErrorCode,
    config::{self, ResolvedConfig},
    health::{Health, State},
    home::Home,
    lifecycle::{Registry, Service, ServiceSpec, StopOutcome},
    state,
    token::{ActiveCredential, ApiToken},
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

const MAX_REQUEST: u64 = 64 * 1024;

/// Operations accepted by the local control socket.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Status,
    ConfigShow,
    ModelInspect { model: String },
    ApiTokenCreate,
    ApiTokenRotate,
    ProviderCredentialSet { id: String, credential: String },
    ProviderCredentialRemove { id: String },
    Reload,
    MaintenanceEnter,
    MaintenanceLeave,
    Stop,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    v: u8,
    op: Operation,
}

/// Private reply shared by the CLI and daemon; Serde validates the outcome.
#[derive(Serialize, Deserialize)]
struct Response {
    v: u8,
    result: Result<serde_json::Value, Error>,
}

impl Response {
    fn new(result: Result<serde_json::Value, Error>) -> Self {
        Self { v: 1, result }
    }
}

/// Lifecycle service that owns the listener and handles one request at a time.
#[derive(Clone)]
pub struct Control {
    path: PathBuf,
    listener: Arc<Mutex<Option<Arc<UnixListener>>>>,
    started: Arc<Notify>,
    credential: ActiveCredential,
    credential_work: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    metadata: MetadataHandle,
    config_updates: tokio::sync::watch::Sender<ResolvedConfig>,
}

impl Control {
    /// Creates the service without binding its socket.
    pub fn new(
        path: PathBuf,
        credential: ActiveCredential,
        metadata: MetadataHandle,
        config_updates: tokio::sync::watch::Sender<ResolvedConfig>,
    ) -> Self {
        Self {
            path,
            listener: Arc::new(Mutex::new(None)),
            started: Arc::new(Notify::new()),
            credential,
            credential_work: Arc::new(Mutex::new(None)),
            metadata,
            config_updates,
        }
    }

    fn status(&self, health: &Health) -> serde_json::Value {
        let mut status = serde_json::json!(health.status());
        status["model_metadata"] = self.metadata.diagnostics();
        status
    }

    async fn change_credential(
        &self,
        path: PathBuf,
        operation: Operation,
    ) -> Result<serde_json::Value, Error> {
        let credential = self.credential.clone();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let work = tokio::task::spawn_blocking(move || {
            let home = Home {
                path,
                source: ethos_core::home::Source::Argument,
            };
            let result = match operation {
                Operation::ApiTokenCreate | Operation::ApiTokenRotate => {
                    issue_token(&home.state_path(), &credential, operation)
                }
                _ => change_provider_credential(&home, &operation)
                    .map(|()| serde_json::json!({"updated":true})),
            };
            let _ = sender.send(result);
        });
        *self.credential_work.lock().unwrap() = Some(work);
        receiver
            .await
            .map_err(|_| Error::new(ErrorCode::CriticalFailure, "credential worker failed"))?
    }

    /// Called after the serving future is dropped, before releasing instance ownership.
    pub async fn drain_credentials(&self, deadline: Instant) {
        let work = self.credential_work.lock().unwrap().take();
        if let Some(work) = work {
            match tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), work)
                .await
            {
                Ok(Ok(())) => {}
                _ => {
                    eprintln!(
                        "critical_failure: credential work did not finish safely before shutdown"
                    );
                    std::process::exit(4);
                }
            }
        }
    }

    fn remove_owned_socket(&self, metadata: &fs::Metadata, reason: &str) -> Result<(), Error> {
        let home =
            fs::metadata(self.path.parent().unwrap().parent().unwrap()).map_err(control_io)?;
        if !metadata.file_type().is_socket() || metadata.uid() != home.uid() {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                format!("{} {reason}", self.path.display()),
            ));
        }
        fs::remove_file(&self.path).map_err(control_io)
    }

    /// Waits for the lifecycle registry to bind the listener, then serves requests.
    ///
    /// Serial handling keeps config replacement and generation changes ordered
    /// with later `config_show` and `status` requests.
    pub async fn serve(
        &self,
        health: &Health,
        services: &Mutex<Registry>,
        active: &mut ResolvedConfig,
        home: &Home,
    ) -> Result<UnixStream, Error> {
        self.started.notified().await;
        let listener = self
            .listener
            .lock()
            .unwrap()
            .as_ref()
            .cloned()
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::CriticalFailure,
                    "control listener is not started",
                )
            })?;
        loop {
            let (stream, _) = listener.accept().await.map_err(|e| {
                Error::new(ErrorCode::CriticalFailure, format!("control accept: {e}"))
            })?;
            match handle(stream, health, services, active, home, self).await {
                Ok(Some(stream)) => return Ok(stream),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(code = %error.code, message = %error.message, "control request failed");
                }
            }
        }
    }
}

impl Service for Control {
    fn spec(&self) -> ServiceSpec {
        ServiceSpec {
            name: "control",
            dependencies: &[],
            critical: true,
        }
    }

    fn start(&mut self) -> Result<(), Error> {
        // An old path can be removed only when it is still an owner-owned socket.
        match fs::symlink_metadata(&self.path) {
            Ok(metadata) => self.remove_owned_socket(&metadata, "is not an owner-owned socket")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(control_io(error)),
        }
        let listener = UnixListener::bind(&self.path).map_err(control_io)?;
        fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600)).map_err(control_io)?;
        *self.listener.lock().unwrap() = Some(Arc::new(listener));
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
            Err(Error::new(
                ErrorCode::Unavailable,
                "control listener is absent",
            ))
        }
    }

    fn stop(&mut self, _: Instant) -> Result<StopOutcome, Error> {
        if self.listener.lock().unwrap().take().is_none() {
            return Ok(StopOutcome::Completed);
        }
        let metadata = fs::symlink_metadata(&self.path).map_err(control_io)?;
        self.remove_owned_socket(&metadata, "changed type while running")?;
        Ok(StopOutcome::Completed)
    }
}

async fn handle(
    mut stream: UnixStream,
    health: &Health,
    services: &Mutex<Registry>,
    active: &mut ResolvedConfig,
    home: &Home,
    control: &Control,
) -> Result<Option<UnixStream>, Error> {
    // Read until the client closes its write half, with a size and time limit.
    let mut bytes = Vec::new();
    let read = tokio::time::timeout(
        Duration::from_secs(5),
        (&mut stream).take(MAX_REQUEST + 1).read_to_end(&mut bytes),
    )
    .await
    .map_err(|_| Error::new(ErrorCode::InvalidRequest, "control request timed out"))?
    .map_err(control_io)?;
    let response = if read as u64 > MAX_REQUEST {
        failure(ErrorCode::InvalidRequest, "control request exceeds 64 KiB")
    } else {
        match serde_json::from_slice::<Request>(&bytes) {
            Ok(Request { v: 1, op }) => {
                let result: Result<serde_json::Value, Error> = match op {
                    Operation::Status => Ok(control.status(health)),
                    Operation::ConfigShow => Ok(config_data(active)),
                    _ if health.status().state == State::Starting => Err(Error::new(
                        ErrorCode::Unavailable,
                        "instance startup is still in progress",
                    )),
                    Operation::Reload => reload(active, home, health, control).await,
                    Operation::ModelInspect { model } => {
                        crate::model_inspection::running(
                            active,
                            home,
                            &control.metadata.client,
                            &model,
                        )
                        .await
                    }
                    operation @ (Operation::ApiTokenCreate
                    | Operation::ApiTokenRotate
                    | Operation::ProviderCredentialSet { .. }
                    | Operation::ProviderCredentialRemove { .. }) => {
                        control
                            .change_credential(home.path.clone(), operation)
                            .await
                    }
                    Operation::MaintenanceEnter => health
                        .enter_maintenance()
                        .map(|()| serde_json::json!(health.status())),
                    Operation::MaintenanceLeave => health
                        .leave_maintenance(services.lock().unwrap().critical_healthy())
                        .map(|()| serde_json::json!(health.status())),
                    Operation::Stop => return Ok(Some(stream)),
                };
                Response::new(result)
            }
            _ => failure(ErrorCode::InvalidRequest, "expected protocol v1 request"),
        }
    };
    let mut output = serde_json::to_vec(&response)
        .map_err(|e| Error::new(ErrorCode::CriticalFailure, e.to_string()))?;
    output.push(b'\n');
    stream.write_all(&output).await.map_err(control_io)?;
    stream.shutdown().await.map_err(control_io)?;
    Ok(None)
}

/// Shared mutation path for a running daemon or a stopped CLI holding the lock.
pub fn change_provider_credential(home: &Home, operation: &Operation) -> Result<(), Error> {
    use base64::prelude::*;
    use ethos_core::provider_credentials;
    let (id, credential) = match operation {
        Operation::ProviderCredentialSet { id, credential } => (id, Some(credential)),
        Operation::ProviderCredentialRemove { id } => (id, None),
        _ => {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "expected a provider credential operation",
            ));
        }
    };
    let provider = id
        .parse::<ethos_core::config::ProviderId>()
        .map_err(|error| Error::new(ErrorCode::NotFound, error.message))?;
    match credential {
        Some(encoded) => {
            let bytes = BASE64_STANDARD.decode(encoded).map_err(|_| {
                Error::new(ErrorCode::InvalidRequest, "invalid credential encoding")
            })?;
            provider_credentials::set(home, provider.as_str(), &bytes)
        }
        None => provider_credentials::remove(home, provider.as_str()),
    }
}

fn issue_token(
    path: &std::path::Path,
    credential: &ActiveCredential,
    operation: Operation,
) -> Result<serde_json::Value, Error> {
    // Shutdown tracks this worker through both commit and snapshot publication.
    let token = ApiToken::generate()?;
    match operation {
        Operation::ApiTokenCreate => state::create_api_credential(path, token.hash())?,
        Operation::ApiTokenRotate => state::rotate_api_credential(path, token.hash())?,
        _ => unreachable!(),
    }
    credential.replace(*token.hash());
    Ok(serde_json::json!({"token": token.reveal()}))
}

/// Replies to a host stop only after the daemon has released ownership.
pub async fn finish_stop(
    mut stream: UnixStream,
    result: &Result<(), Error>,
    health: &Health,
) -> Result<(), Error> {
    let response = match result {
        Ok(()) => Response::new(Ok(serde_json::json!(health.status()))),
        Err(error) => failure(error.code, &error.message),
    };
    let mut output = serde_json::to_vec(&response)
        .map_err(|error| Error::new(ErrorCode::CriticalFailure, error.to_string()))?;
    output.push(b'\n');
    stream.write_all(&output).await.map_err(control_io)?;
    stream.shutdown().await.map_err(control_io)
}

async fn reload(
    active: &mut ResolvedConfig,
    home: &Home,
    health: &Health,
    control: &Control,
) -> Result<serde_json::Value, Error> {
    // Validate the whole candidate before changing the active snapshot.
    let candidate = config::load_with_sources(&home.config_path())?;
    let fields = config::restart_fields(&active.config, &candidate.config);
    if !fields.is_empty() {
        return Err(Error::new(
            ErrorCode::RestartRequired,
            format!(
                "restart required for: {}",
                fields
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    *active = candidate;
    control.config_updates.send_replace(active.clone());
    health.increment_config_generation();
    let refreshed = control.metadata.refresh().await;
    if let Err(error) = refreshed {
        let diagnostics = control.metadata.diagnostics();
        return Err(Error::new(
            ErrorCode::Unavailable,
            format!(
                "configuration applied (generation {}); metadata refresh incomplete; active catalogue revision: {}; {}",
                health.status().config_generation,
                diagnostics["revision"].as_str().unwrap_or("none"),
                error.message,
            ),
        ));
    }
    Ok(control.status(health))
}

/// Encodes effective values and their sources for both live and stopped CLI reads.
pub fn config_data(active: &ResolvedConfig) -> serde_json::Value {
    serde_json::json!({
        "schema_version": active.config.schema_version,
        "logging_level": active.config.logging.level,
        "logging_source": active.logging_source,
        "grace_seconds": active.config.shutdown.grace_seconds,
        "shutdown_source": active.shutdown_source,
        "api_listen": active.config.api.listen.to_string(),
        "api_source": active.api_source,
        "openai": active.config.openai,
        "ollama": active.config.ollama,
        "fallback_context_tokens": active.config.are.fallback_context_tokens,
        "fallback_context_source": active.are_fallback_source,
    })
}

fn failure(code: ErrorCode, message: &str) -> Response {
    Response::new(Err(Error::new(code, message)))
}

fn control_io(error: std::io::Error) -> Error {
    Error::new(ErrorCode::Unavailable, format!("control socket: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethos_core::home::Source;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Uncertain;

    impl Service for Uncertain {
        fn spec(&self) -> ServiceSpec {
            ServiceSpec {
                name: "work",
                dependencies: &["control"],
                critical: true,
            }
        }

        fn start(&mut self) -> Result<(), Error> {
            Ok(())
        }

        fn recover(&mut self) -> Result<(), Error> {
            Ok(())
        }

        fn health(&self) -> Result<(), Error> {
            Ok(())
        }

        fn stop(&mut self, _: Instant) -> Result<StopOutcome, Error> {
            Ok(StopOutcome::Unknown)
        }
    }

    #[tokio::test]
    async fn serves_status_but_rejects_changes_during_startup() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = Home {
            path: std::env::temp_dir().join(format!(
                "es-{}-{}",
                std::process::id(),
                unique % 1_000_000
            )),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        let (_, metadata) = crate::metadata_service::MetadataService::for_test(
            home.path.clone(),
            Instant::now() + Duration::from_secs(5),
        );
        let control = Control::new(
            home.control_path(),
            ActiveCredential::new(None),
            metadata,
            tokio::sync::watch::channel(config::load_with_sources(&home.config_path()).unwrap()).0,
        );
        let mut registry = Registry::new(vec![Box::new(control.clone())]).unwrap();
        registry
            .start_all(false, Instant::now() + Duration::from_secs(5))
            .unwrap();
        let services = Mutex::new(registry);
        let health = Health::new("instance".into(), 1);
        let mut active = config::load_with_sources(&home.config_path()).unwrap();
        let path = home.control_path();
        {
            let mut serving = Box::pin(control.serve(&health, &services, &mut active, &home));
            tokio::time::timeout(Duration::from_secs(2), async {
                let status = tokio::select! {
                    result = request(&path, Operation::Status) => result.unwrap().unwrap(),
                    result = &mut serving => panic!("control server exited: {result:?}"),
                };
                assert_eq!(status["state"], "starting");
                let rejected = tokio::select! {
                    result = request(&path, Operation::Reload) => result.unwrap_err(),
                    result = &mut serving => panic!("control server exited: {result:?}"),
                };
                assert_eq!(rejected.code, ErrorCode::Unavailable);
                let rejected = tokio::select! {
                    result = request(&path, Operation::MaintenanceEnter) => result.unwrap_err(),
                    result = &mut serving => panic!("control server exited: {result:?}"),
                };
                assert_eq!(rejected.code, ErrorCode::Unavailable);
                assert_eq!(health.status().state, State::Starting);
                health.publish_ready(Vec::new()).unwrap();
                let status = tokio::select! {
                    result = request(&path, Operation::Status) => result.unwrap().unwrap(),
                    result = &mut serving => panic!("control server exited: {result:?}"),
                };
                assert_eq!(status["state"], "ready");
                let first = tokio::select! {
                    result = request(&path, Operation::ApiTokenCreate) => result.unwrap().unwrap(),
                    result = &mut serving => panic!("control server exited: {result:?}"),
                };
                let first = first["token"].as_str().unwrap();
                assert!(control.credential.accepts(first));
                let rotated = tokio::select! {
                    result = request(&path, Operation::ApiTokenRotate) => result.unwrap().unwrap(),
                    result = &mut serving => panic!("control server exited: {result:?}"),
                };
                let rotated = rotated["token"].as_str().unwrap();
                assert!(!control.credential.accepts(first));
                assert!(control.credential.accepts(rotated));
            })
            .await
            .unwrap();
        }
        services
            .lock()
            .unwrap()
            .stop_all(Instant::now() + Duration::from_secs(5));
        fs::remove_dir_all(home.path).unwrap();
    }

    #[tokio::test]
    async fn broken_stop_connection_is_unavailable() {
        let path = std::env::temp_dir().join(format!("eb-{}", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let client = tokio::spawn(async move { request(&path, Operation::Stop).await });
        let (stream, _) = listener.accept().await.unwrap();
        drop(stream);
        let error = client.await.unwrap().unwrap_err();
        assert_eq!(error.code, ErrorCode::Unavailable);
        fs::remove_file(listener.local_addr().unwrap().as_pathname().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn control_socket_closes_after_unknown_dependent_outcome() {
        let home = Home {
            path: std::env::temp_dir().join(format!("eu-{}", std::process::id())),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        let (_, metadata) = crate::metadata_service::MetadataService::for_test(
            home.path.clone(),
            Instant::now() + Duration::from_secs(5),
        );
        let mut control = Control::new(
            home.control_path(),
            ActiveCredential::new(None),
            metadata,
            tokio::sync::watch::channel(config::load_with_sources(&home.config_path()).unwrap()).0,
        );
        let mut registry =
            Registry::new(vec![Box::new(control.clone()), Box::new(Uncertain)]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        registry.start_all(false, deadline).unwrap();
        assert_eq!(registry.stop_all(deadline), StopOutcome::Unknown);
        assert!(home.control_path().exists());
        assert_eq!(control.stop(deadline).unwrap(), StopOutcome::Completed);
        assert!(!home.control_path().exists());
        drop(registry);
        fs::remove_dir_all(home.path).unwrap();
    }
}
