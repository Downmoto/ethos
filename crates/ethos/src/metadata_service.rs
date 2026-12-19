//! Instance lifecycle ownership of the runtime metadata snapshot and refresh work.

use ethos_core::{
    Error, ErrorCode,
    health::Health,
    home::{Home, Source},
    lifecycle::{Service, ServiceCause, ServiceSpec, StopOutcome},
    metadata::{MetadataClient, MetadataRequest},
    metadata_cache::{self, CachedMetadata},
};
use model_provider::{
    metadata::download::Download,
    provider::{Provider, ProviderId},
};
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

mod providers;

pub(crate) const REQUEST_BUDGET: Duration = Duration::from_secs(15);
pub const NAME: &str = "model_metadata";

#[derive(Default)]
struct Snapshot {
    cached: Option<Arc<CachedMetadata>>,
    startup_refresh_pending: bool,
    failure: Option<ErrorCode>,
    providers: std::collections::BTreeMap<(ProviderId, String), providers::ProviderSnapshot>,
    provider_failure: Option<ErrorCode>,
}

#[derive(Clone)]
pub struct MetadataHandle {
    state: Arc<Mutex<Snapshot>>,
    cancel: watch::Sender<bool>,
    pub client: MetadataClient,
    health: Health,
}

impl MetadataHandle {
    /// Enqueues a forced GET. Accepted work survives a dropped caller.
    pub async fn refresh(&self) -> Result<(), Error> {
        if *self.cancel.borrow() {
            return Err(worker_error());
        }
        self.client.refresh().await
    }

    pub fn diagnostics(&self) -> serde_json::Value {
        let state = self.state.lock().unwrap();
        serde_json::json!({
            "source": model_provider::metadata::download::SOURCE,
            "revision": state.cached.as_ref().map(|cached| cached.revision()),
            "fetched_at": state.cached.as_ref().map(|cached| cached.fetched_at()),
            "validated_at": state.cached.as_ref().map(|cached| cached.validated_at()),
            "refresh_error": state.failure,
            "startup_refresh_pending": state.startup_refresh_pending,
            "provider_refresh_error": state.provider_failure,
            // Keep status below the control response limit, regardless of cache size.
            "provider_count": state.providers.len(),
            "provider_details_truncated": state.providers.len() > 16,
            "providers": state.providers.iter().take(16).map(|((id,model), snapshot)| serde_json::json!({
                "provider_id": id, "model": model.chars().take(256).collect::<String>(),
                "model_truncated": model.chars().nth(256).is_some(),
                "revision": snapshot.cached.as_ref().map(|cached| cached.revision()),
                "fetched_at": snapshot.cached.as_ref().map(|cached| cached.fetched_at()),
                "metadata": snapshot.cached.as_ref().map(|cached| serde_json::json!({
                    "native_context_tokens": cached.metadata().native_context_tokens,
                    "configured_context_tokens": cached.metadata().configured_context_tokens,
                    "observed_context_tokens": cached.metadata().observed_context_tokens,
                })),
                "refresh_error": snapshot.failure,
            })).collect::<Vec<_>>(),
        })
    }
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }
    pub fn causes(&self) -> Vec<ServiceCause> {
        let state = self.state.lock().unwrap();
        state
            .failure
            .or(state.provider_failure)
            .or(state
                .startup_refresh_pending
                .then_some(ErrorCode::DeadlineExpired))
            .or_else(|| state.providers.values().find_map(|record| record.failure))
            .map(|code| ServiceCause {
                service: NAME,
                code,
                resource_id: None,
            })
            .into_iter()
            .collect()
    }
}

pub struct MetadataService {
    home: PathBuf,
    runtime: tokio::runtime::Handle,
    deadline: Instant,
    snapshot: MetadataHandle,
    requests: Option<tokio::sync::mpsc::Receiver<MetadataRequest>>,
    finished: Option<mpsc::Receiver<()>>,
    started: bool,
    discovery: providers::Discovery,
}

impl MetadataService {
    pub fn new(
        home: PathBuf,
        deadline: Instant,
        providers: impl Iterator<Item = Provider>,
        workspaces: crate::workspace_service::WorkspaceHandle,
        health: Health,
    ) -> (Self, MetadataHandle) {
        let (cancel, _) = watch::channel(false);
        let (client, receiver) = MetadataClient::channel();
        let snapshot = MetadataHandle {
            state: Arc::new(Mutex::new(Snapshot::default())),
            cancel,
            client,
            health,
        };
        (
            Self {
                discovery: providers::Discovery {
                    home: home.clone(),
                    providers: providers
                        .filter(|p| p.discovery().is_some())
                        .map(|p| (p.id(), p))
                        .collect(),
                    workspaces,
                },
                home,
                runtime: tokio::runtime::Handle::current(),
                deadline,
                snapshot: snapshot.clone(),
                requests: Some(receiver),
                finished: None,
                started: false,
            },
            snapshot,
        )
    }

    #[cfg(test)]
    pub fn for_test(home: PathBuf, deadline: Instant) -> (Self, MetadataHandle) {
        let (_, workspaces) =
            crate::workspace_service::WorkspaceService::new(home.join("workspaces"));
        Self::new(
            home,
            deadline,
            std::iter::empty(),
            workspaces,
            Health::new("test".into(), 1),
        )
    }
}

impl Service for MetadataService {
    fn spec(&self) -> ServiceSpec {
        ServiceSpec {
            name: NAME,
            dependencies: &["control", crate::workspace_service::NAME],
            // Dependents require this service to initialise. Refresh failures keep
            // startup available with cached or empty metadata and degraded health.
            critical: true,
        }
    }

    fn start(&mut self) -> Result<(), Error> {
        let (ready, readiness) = mpsc::channel();
        let (finished, completion) = mpsc::channel();
        self.finished = Some(completion);
        let path = self.home.clone();
        let snapshot = self.snapshot.clone();
        let mut cancel = self.snapshot.cancel.subscribe();
        let mut requests = self.requests.take().ok_or_else(worker_error)?;
        let discovery = self.discovery.clone();
        let now = Instant::now();
        let budget = self.deadline.saturating_duration_since(now);
        let refresh_deadline = now + (budget / 2).min(Duration::from_secs(15));
        // Keep time for dependent services even if accepted cache work is slow.
        let publish_deadline = now + (budget - budget / 4);
        self.runtime.spawn(async move {
            let mut queued_refresh = None;
            let initial_cancel = cancel.clone();
            let initial_refresh = async {
                let (_, result) = tokio::join!(
                    initialise(path.clone(), &snapshot, initial_cancel.clone(), refresh_deadline, download),
                    discovery.refresh_saved(&snapshot, initial_cancel, refresh_deadline),
                );
                let mut state = snapshot.state.lock().unwrap();
                state.provider_failure = result.err().map(|error| error.code);
                state.startup_refresh_pending = false;
            };
            tokio::pin!(initial_refresh);
            tokio::select! {
                biased;
                () = &mut initial_refresh => {
                    let _ = ready.send(());
                }
                () = tokio::time::sleep_until(publish_deadline.into()) => {
                    snapshot.state.lock().unwrap().startup_refresh_pending = true;
                    let _ = ready.send(());
                    loop {
                        tokio::select! {
                            biased;
                            () = &mut initial_refresh => break,
                            request = requests.recv() => match request {
                                Some(MetadataRequest::Resolve { provider, model, reply, .. }) => {
                                    let _ = reply.send(providers::snapshot_for(&snapshot, &provider, &model));
                                }
                                // Finish startup writes before accepting a replacement.
                                other => {
                                    queued_refresh = other;
                                    initial_refresh.await;
                                    break;
                                }
                            },
                        }
                    }
                    snapshot.health.set_service_cause(NAME, snapshot.causes().first().map(|cause| cause.code));
                }
            }
            while !*cancel.borrow() {
                tokio::select! {
                    biased;
                    _ = cancel.changed() => break,
                    request = async {
                        match queued_refresh.take() {
                            Some(request) => Some(request),
                            None => requests.recv().await,
                        }
                    } => {
                        let Some(request) = request else { break; };
                        let deadline = Instant::now() + REQUEST_BUDGET;
                        match request {
                        MetadataRequest::Resolve { provider, model, credential, reply } => {
                            let result = discovery.resolve(&snapshot, provider, model, credential, cancel.clone(), deadline).await;
                            snapshot.health.set_service_cause(NAME, snapshot.causes().first().map(|cause| cause.code));
                            let _ = reply.send(result);
                        },
                        MetadataRequest::Refresh(reply) => {
                        let (catalogue, providers) = tokio::join!(
                            refresh(&path, &snapshot, cancel.clone(), deadline, download(None)),
                            discovery.refresh_saved(&snapshot, cancel.clone(), deadline),
                        );
                        snapshot.state.lock().unwrap().provider_failure = providers.as_ref().err().map(|error| error.code);
                        let result = match (catalogue, providers) {
                            (Ok(()), Ok(())) => Ok(()),
                            (Err(error), Ok(())) => Err(Error::new(ErrorCode::Unavailable, format!("catalogue refresh failed: {}; provider refresh completed", error.message))),
                            (Ok(()), Err(error)) => Err(Error::new(ErrorCode::Unavailable, format!("catalogue refreshed; provider refresh failed: {}", error.message))),
                            (Err(catalogue), Err(providers)) => Err(Error::new(ErrorCode::Unavailable, format!("catalogue refresh failed: {}; provider refresh failed: {}", catalogue.message, providers.message))),
                        };
                        snapshot.health.set_service_cause(NAME, snapshot.causes().first().map(|cause| cause.code));
                        let _ = reply.send(result);
                        },
                        }
                    }
                }
            }
            let _ = finished.send(());
        });
        readiness
            .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| {
                Error::new(
                    ErrorCode::DeadlineExpired,
                    "metadata startup did not finish before its deadline",
                )
            })?;
        self.started = true;
        Ok(())
    }

    fn recover(&mut self) -> Result<(), Error> {
        Ok(())
    }

    fn health(&self) -> Result<(), Error> {
        if self.started {
            Ok(())
        } else {
            Err(worker_error())
        }
    }

    fn stop(&mut self, deadline: Instant) -> Result<StopOutcome, Error> {
        self.snapshot.cancel();
        if let Some(finished) = self.finished.as_ref() {
            match finished.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(()) => {
                    self.finished.take();
                }
                Err(_) => return Ok(StopOutcome::Unknown),
            }
        }
        self.started = false;
        Ok(StopOutcome::Completed)
    }
}

fn worker_error() -> Error {
    Error::new(ErrorCode::Unavailable, "model metadata worker failed")
}

fn report(snapshot: &MetadataHandle, error: &Error) {
    tracing::warn!(code = %error.code, message = %error.message, "model metadata unavailable or stale");
    snapshot.state.lock().unwrap().failure = Some(error.code);
}

async fn download(etag: Option<String>) -> Result<Download, Error> {
    #[cfg(feature = "test-fixtures")]
    {
        crate::fixtures::metadata_download(etag).await
    }
    #[cfg(not(feature = "test-fixtures"))]
    {
        model_provider::metadata::download::MetadataClient::new()
            .map_err(|error| Error::new(ErrorCode::Unavailable, error.message))?
            .fetch(etag.as_deref())
            .await
            .map_err(|error| Error::new(ErrorCode::Unavailable, error.message))
    }
}

async fn initialise<F: Future<Output = Result<Download, Error>>>(
    home: PathBuf,
    snapshot: &MetadataHandle,
    cancel: watch::Receiver<bool>,
    deadline: Instant,
    fetch: impl FnOnce(Option<String>) -> F,
) {
    let path = home.clone();
    match tokio::task::spawn_blocking(move || {
        metadata_cache::load(&Home {
            path,
            source: Source::Argument,
        })
    })
    .await
    {
        Ok(Ok(cached)) => snapshot.state.lock().unwrap().cached = cached.map(Arc::new),
        Ok(Err(error)) => report(snapshot, &error),
        Err(_) => report(snapshot, &worker_error()),
    }
    let etag = snapshot
        .state
        .lock()
        .unwrap()
        .cached
        .as_ref()
        .and_then(|cached| cached.etag().map(str::to_owned));
    let _ = refresh(&home, snapshot, cancel, deadline, fetch(etag)).await;
}

async fn refresh(
    home: &Path,
    snapshot: &MetadataHandle,
    mut cancel: watch::Receiver<bool>,
    deadline: Instant,
    download: impl Future<Output = Result<Download, Error>>,
) -> Result<(), Error> {
    let result = if *cancel.borrow() {
        Err(worker_error())
    } else {
        tokio::select! {
            biased;
            _ = cancel.changed() => Err(worker_error()),
            result = tokio::time::timeout_at(deadline.into(), download) => result.unwrap_or_else(|_| Err(Error::new(ErrorCode::Unavailable, "model metadata refresh timed out"))),
        }
    };
    let cached = snapshot.state.lock().unwrap().cached.clone();
    let home = home.to_path_buf();
    let result = match result {
        Ok(download) => tokio::task::spawn_blocking(move || {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| worker_error())?
                .as_secs();
            let candidate = match download {
                Download::Updated { document, etag } => CachedMetadata::new(document, etag, now)
                    .map_err(|error| Error::new(ErrorCode::Unavailable, error.message))?,
                Download::NotModified => cached.ok_or_else(worker_error)?.revalidated(now)?,
            };
            #[cfg(feature = "test-fixtures")]
            crate::fixtures::before_metadata_save();
            metadata_cache::save(
                &Home {
                    path: home,
                    source: Source::Argument,
                },
                &candidate,
            )?;
            Ok(candidate)
        })
        .await
        .unwrap_or_else(|_| Err(worker_error())),
        Err(error) => Err(error),
    };
    match result {
        Ok(cached) => {
            tracing::info!(revision = cached.revision(), "model metadata refreshed");
            let mut state = snapshot.state.lock().unwrap();
            state.cached = Some(Arc::new(cached));
            state.failure = None;
            Ok(())
        }
        Err(error) => {
            report(snapshot, &error);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethos_core::health::{Health, State};
    use std::fs;

    #[cfg(feature = "test-fixtures")]
    #[tokio::test]
    async fn first_preparation_coalesces_discovery_and_retains_request_snapshots() {
        use crate::workspace_service::WorkspaceService;
        use ethos_core::metadata_cache::provider::{
            self as provider_cache, CachedProviderMetadata,
        };
        use ethos_domain::workspace::{agent::AgentSpec, owner::WorkspaceOwner};
        use model_provider::metadata::ProviderMetadata;
        let home = home();
        let _lock = home.lock().unwrap();
        let owner = WorkspaceOwner::create(&home.workspaces_path(), "one").unwrap();
        let id = owner.manifest().id;
        owner.close().unwrap();
        let config = ethos_core::config::load_with_sources(&home.config_path()).unwrap();
        let health = Health::new("first-use".into(), 1);
        let (mut workspaces, workspace_handle) = WorkspaceService::new(home.workspaces_path());
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut service, handle) = MetadataService::new(
            home.path.clone(),
            deadline,
            config.config.providers(),
            workspace_handle.clone(),
            health.clone(),
        );
        let (mut service, mut workspaces) = tokio::task::spawn_blocking(move || {
            workspaces.start().unwrap();
            service.start().unwrap();
            (service, workspaces)
        })
        .await
        .unwrap();
        health.publish_ready(handle.causes()).unwrap();
        let cell = workspace_handle
            .list()
            .unwrap()
            .into_iter()
            .find(|entry| entry.id == id)
            .unwrap()
            .cell
            .unwrap();
        let definition = cell
            .run(|owner| {
                owner.create_agent(AgentSpec {
                    name: "new".into(),
                    model: "ollama/namespace/model:tag".into(),
                    options: Default::default(),
                    capabilities: Vec::new(),
                })
            })
            .await
            .unwrap();
        let (first, concurrent) = tokio::join!(
            are::prepare_agent(&home, &config, definition.clone(), &handle.client),
            are::prepare_agent(&home, &config, definition.clone(), &handle.client),
        );
        let first = first.unwrap();
        let concurrent = concurrent.unwrap();
        let original = first.metadata.provider.as_ref().unwrap();
        assert_eq!(original.metadata().observed_context_tokens, Some(4096));
        assert!(Arc::ptr_eq(
            original,
            concurrent.metadata.provider.as_ref().unwrap()
        ));
        // A catalogue-only agent sharing the exact name must never trigger discovery.
        cell.run(|owner| {
            owner.create_agent(AgentSpec {
                name: "catalogue".into(),
                model: "openai/namespace/model:tag".into(),
                options: Default::default(),
                capabilities: Vec::new(),
            })
        })
        .await
        .unwrap();
        handle.refresh().await.unwrap();
        let remote = handle
            .client
            .resolve(
                config.config.provider(ProviderId::OpenAi),
                "namespace/model:tag".into(),
                None,
            )
            .await
            .unwrap();
        assert!(remote.provider.is_none());
        assert!(remote.discovery_error.is_none());
        let diagnostics = handle.diagnostics();
        assert_eq!(diagnostics["provider_count"], 1);
        assert_eq!(diagnostics["providers"][0]["provider_id"], "ollama");
        let later = are::prepare_agent(&home, &config, definition, &handle.client)
            .await
            .unwrap();
        assert_eq!(
            later
                .metadata
                .provider
                .unwrap()
                .metadata()
                .observed_context_tokens,
            Some(2048)
        );
        assert_eq!(original.metadata().observed_context_tokens, Some(4096));

        assert_eq!(first.limits.context_window.as_ref().unwrap().tokens, 4096);
        assert_eq!(later.limits.context_window.as_ref().unwrap().tokens, 2048);
        let text = fs::read_to_string(home.config_path()).unwrap();
        fs::write(
            home.config_path(),
            format!("{text}\n[are]\nfallback_context_tokens=1024\n"),
        )
        .unwrap();
        let changed = ethos_core::config::load_with_sources(&home.config_path()).unwrap();
        let definition = cell
            .run(|owner| owner.agents())
            .await
            .unwrap()
            .items
            .into_iter()
            .find(|agent| agent.spec.model == "ollama/namespace/model:tag")
            .unwrap();
        let smaller = are::prepare_agent(&home, &changed, definition, &handle.client)
            .await
            .unwrap();
        assert_eq!(smaller.limits.context_window.unwrap().tokens, 1024);
        assert_eq!(
            smaller.limits.fallback.unwrap().source,
            ethos_core::config::ValueSource::File
        );
        assert_eq!(first.limits.context_window.as_ref().unwrap().tokens, 4096);

        let cached = CachedProviderMetadata::new(
            &config
                .config
                .provider(model_provider::provider::ProviderId::Ollama),
            ProviderMetadata {
                model: "missing/model".into(),
                native_context_tokens: Some(65536),
                configured_context_tokens: None,
                observed_context_tokens: Some(512),
                capabilities: None,
            },
            100,
        )
        .unwrap();
        provider_cache::save(&home, &cached).unwrap();
        for model in ["missing/model", "missing/empty"] {
            let name = model.to_owned();
            let definition = cell
                .run(move |owner| {
                    owner.create_agent(AgentSpec {
                        name: "unknown".into(),
                        model: format!("ollama/{name}"),
                        options: Default::default(),
                        capabilities: Vec::new(),
                    })
                })
                .await
                .unwrap();
            let prepared = are::prepare_agent(&home, &config, definition.clone(), &handle.client)
                .await
                .unwrap();
            assert_eq!(
                prepared.metadata.discovery_error,
                Some(ErrorCode::Unavailable)
            );
            assert_eq!(
                prepared.metadata.provider.is_some(),
                model == "missing/model"
            );
            let repeated = are::prepare_agent(&home, &config, definition, &handle.client)
                .await
                .unwrap();
            assert_eq!(
                repeated.metadata.discovery_error,
                prepared.metadata.discovery_error
            );
        }
        let changed_connection =
            model_provider::provider::Provider::Ollama(model_provider::provider::OllamaProvider {
                base_url: "http://127.0.0.1:11435/v1".into(),
                ..Default::default()
            });
        let other = handle
            .client
            .resolve(changed_connection, "missing/model".into(), None)
            .await
            .unwrap();
        assert!(other.provider.is_none());
        assert_eq!(other.discovery_error, Some(ErrorCode::Unavailable));
        assert_eq!(health.status().state, State::Degraded);
        health.begin_stop().unwrap();
        handle.cancel();
        tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            assert_eq!(service.stop(deadline).unwrap(), StopOutcome::Completed);
            assert_eq!(workspaces.stop(deadline).unwrap(), StopOutcome::Completed);
        })
        .await
        .unwrap();
        fs::remove_dir_all(home.path).unwrap();
    }

    #[tokio::test]
    async fn status_bounds_details_without_changing_exact_model_keys() {
        let home = home();
        let (_, handle) = MetadataService::for_test(home.path.clone(), Instant::now());
        for index in 0..17 {
            handle.state.lock().unwrap().providers.insert(
                (
                    ProviderId::Ollama,
                    format!("{index:03}{}", "x".repeat(50000)),
                ),
                providers::ProviderSnapshot {
                    source: "http://127.0.0.1:11434/v1".into(),
                    cached: None,
                    failure: Some(ErrorCode::Unavailable),
                },
            );
        }
        let diagnostics = handle.diagnostics();
        assert_eq!(diagnostics["provider_count"], 17);
        assert_eq!(diagnostics["provider_details_truncated"], true);
        assert_eq!(diagnostics["providers"].as_array().unwrap().len(), 16);
        assert_eq!(
            diagnostics["providers"][0]["model"].as_str().unwrap().len(),
            256
        );
        assert_eq!(diagnostics["providers"][0]["model_truncated"], true);
        assert!(serde_json::to_vec(&diagnostics).unwrap().len() < 32 * 1024);
        assert!(
            handle
                .state
                .lock()
                .unwrap()
                .providers
                .keys()
                .all(|(_, name)| name.len() == 50003)
        );
        fs::remove_dir_all(home.path).unwrap();
    }

    fn home() -> Home {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = Home {
            path: std::env::temp_dir().join(format!(
                "ethos-metadata-service-{}-{nonce}-{sequence}",
                std::process::id()
            )),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        home
    }

    fn updated() -> Download {
        let document = br#"{"openai":{"id":"openai","models":{"example":{"id":"example","type":"chat","api":{"chat-completions":{}}}}}}"#.to_vec();
        Download::Updated {
            document,
            etag: Some("\"one\"".into()),
        }
    }

    #[tokio::test]
    async fn publishes_persisted_metadata_and_retains_it_after_failed_refresh() {
        let home = home();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (_, handle) = MetadataService::for_test(home.path.clone(), deadline);
        initialise(
            home.path.clone(),
            &handle,
            handle.cancel.subscribe(),
            deadline,
            |etag| async move {
                assert!(etag.is_none());
                Ok(updated())
            },
        )
        .await;
        assert!(handle.causes().is_empty());
        let original = handle.state.lock().unwrap().cached.clone().unwrap();
        assert_eq!(
            original.revision(),
            metadata_cache::load(&home).unwrap().unwrap().revision()
        );
        initialise(
            home.path.clone(),
            &handle,
            handle.cancel.subscribe(),
            deadline,
            |etag| async move {
                assert_eq!(etag.as_deref(), Some("\"one\""));
                Err(worker_error())
            },
        )
        .await;
        assert_eq!(handle.causes()[0].code, ErrorCode::Unavailable);
        let error = refresh(
            &home.path,
            &handle,
            handle.cancel.subscribe(),
            deadline,
            async {
                Ok(Download::Updated {
                    document: b"{}".to_vec(),
                    etag: Some("\"invalid\"".into()),
                })
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(
            handle
                .state
                .lock()
                .unwrap()
                .cached
                .as_ref()
                .unwrap()
                .revision(),
            original.revision()
        );
        let persisted = metadata_cache::load(&home).unwrap().unwrap();
        assert_eq!(persisted.revision(), original.revision());
        assert_eq!(persisted.etag(), original.etag());
        initialise(
            home.path.clone(),
            &handle,
            handle.cancel.subscribe(),
            deadline,
            |_| async { Ok(Download::NotModified) },
        )
        .await;
        assert!(handle.causes().is_empty());
        assert_eq!(
            handle
                .state
                .lock()
                .unwrap()
                .cached
                .as_ref()
                .unwrap()
                .revision(),
            original.revision()
        );
        assert_eq!(original.etag(), Some("\"one\""));
        fs::remove_dir_all(home.path).unwrap();
    }

    #[tokio::test]
    async fn failed_or_timed_out_refresh_without_cache_keeps_readiness() {
        let home = home();
        let deadline = Instant::now() + Duration::from_millis(30);
        let (_, handle) = MetadataService::for_test(home.path.clone(), deadline);
        initialise(
            home.path.clone(),
            &handle,
            handle.cancel.subscribe(),
            deadline,
            |_| std::future::pending(),
        )
        .await;
        assert!(handle.state.lock().unwrap().cached.is_none());
        assert!(!home.path.join("cache").exists());
        let health = Health::new("fixture".into(), 1);
        health.publish_ready(handle.causes()).unwrap();
        assert!(health.status().ready);
        assert_eq!(health.status().state, State::Degraded);
        fs::remove_dir_all(home.path).unwrap();
    }

    #[tokio::test]
    async fn corrupt_cache_and_failed_persistence_never_publish_a_candidate() {
        let home = home();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (_, handle) = MetadataService::for_test(home.path.clone(), deadline);
        initialise(
            home.path.clone(),
            &handle,
            handle.cancel.subscribe(),
            deadline,
            |_| async { Ok(updated()) },
        )
        .await;
        let path = home.path.join("cache/model-metadata/models.dev.json");
        fs::write(&path, b"{broken").unwrap();
        let (_, handle) = MetadataService::for_test(home.path.clone(), deadline);
        initialise(
            home.path.clone(),
            &handle,
            handle.cancel.subscribe(),
            deadline,
            |etag| async move {
                assert!(etag.is_none());
                Err(worker_error())
            },
        )
        .await;
        assert!(handle.state.lock().unwrap().cached.is_none());
        assert!(!handle.causes().is_empty());
        assert_eq!(fs::read(&path).unwrap(), b"{broken");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        refresh(
            &home.path,
            &handle,
            handle.cancel.subscribe(),
            deadline,
            async { Ok(updated()) },
        )
        .await
        .unwrap_err();
        assert!(handle.state.lock().unwrap().cached.is_none());
        assert!(!handle.causes().is_empty());
        assert!(path.is_dir());
        fs::remove_dir_all(home.path).unwrap();
    }

    #[tokio::test]
    async fn cancels_in_flight_downloads_and_preserves_unknown_stop_outcomes() {
        let home = home();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut service, handle) = MetadataService::for_test(home.path.clone(), deadline);
        let (entered, receiving) = tokio::sync::oneshot::channel();
        let snapshot = handle.clone();
        let path = home.path.clone();
        let work = tokio::spawn(async move {
            initialise(
                path,
                &snapshot,
                snapshot.cancel.subscribe(),
                deadline,
                |_| async {
                    entered.send(()).unwrap();
                    std::future::pending().await
                },
            )
            .await;
        });
        receiving.await.unwrap();
        handle.cancel();
        tokio::time::timeout(Duration::from_secs(1), work)
            .await
            .unwrap()
            .unwrap();
        assert!(handle.state.lock().unwrap().cached.is_none());

        let (finished, completion) = mpsc::channel();
        service.finished = Some(completion);
        assert_eq!(service.stop(Instant::now()).unwrap(), StopOutcome::Unknown);
        assert_eq!(service.stop(Instant::now()).unwrap(), StopOutcome::Unknown);
        finished.send(()).unwrap();
        assert_eq!(service.stop(deadline).unwrap(), StopOutcome::Completed);
        fs::remove_dir_all(home.path).unwrap();
    }
}
