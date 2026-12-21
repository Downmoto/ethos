//! Foreground instance ownership, service startup, and signal-driven shutdown.

use crate::{
    api::ApiService,
    are_service::AreService,
    control::{self, Control},
    metadata_service::MetadataService,
    workspace_service::WorkspaceService,
};
use ethos_core::{
    Error, ErrorCode,
    config::{self, ResolvedConfig},
    health::Health,
    home::Home,
    lifecycle::{Registry, Service, ServiceCause, StopOutcome},
    state::{self, InstanceState},
    token::ActiveCredential,
};
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::signal::unix::{SignalKind, signal};

// Keeping the lock handle here ties ownership to the full daemon lifetime.
struct Owner {
    home: Home,
    _lock: File,
    config: ResolvedConfig,
    prior: InstanceState,
}

impl Owner {
    // Validation and the dirty database marker precede all service startup.
    fn acquire(home: Home) -> Result<Self, Error> {
        home.validate()?;
        let lock = home.lock()?;
        #[cfg(feature = "test-fixtures")]
        crate::fixtures::after_lock();
        let config = config::load_with_sources(&home.config_path())?;
        let prior = state::begin_run(&home.state_path())?;
        Ok(Self {
            home,
            _lock: lock,
            config,
            prior,
        })
    }
}

/// Install signals before acquiring ownership and marking the instance dirty.
pub async fn run(home: Home) -> Result<(), Error> {
    let mut interrupt = signal(SignalKind::interrupt())
        .map_err(|e| Error::critical(format!("SIGINT handler: {e}")))?;
    let mut terminate = signal(SignalKind::terminate())
        .map_err(|e| Error::critical(format!("SIGTERM handler: {e}")))?;
    let mut owner = Owner::acquire(home)?;
    crate::init_logging(crate::logging_filter(owner.config.config.logging.level));
    let health = Health::new(
        owner.prior.instance_id.clone(),
        owner.prior.run_generation + 1,
    );
    let credential = ActiveCredential::new(state::api_credential_hash(&owner.home.state_path())?);
    let startup_grace = Duration::from_secs(u64::from(owner.config.config.shutdown.grace_seconds));
    let startup_deadline = Instant::now() + startup_grace;
    let (workspace, workspace_handle) = WorkspaceService::new(owner.home.workspaces_path());
    let (metadata, metadata_handle) = MetadataService::new(
        owner.home.path.clone(),
        startup_deadline,
        owner.config.config.providers(),
        workspace_handle.clone(),
        health.clone(),
    );
    let (config_updates, active_config) = tokio::sync::watch::channel(owner.config.clone());
    let registry = workspace_handle.clone();
    let stages = are::pipeline::MiddlewareChain::default();
    #[cfg(feature = "test-fixtures")]
    let stages = crate::fixtures::turn_stages(stages);
    let are = are::AreHandle::new(
        &owner.home,
        active_config,
        metadata_handle.client.clone(),
        health.clone(),
        move |id| registry.get(id),
        stages,
        are::TextPolicy,
    );
    let mut control = Control::new(
        owner.home.control_path(),
        credential.clone(),
        metadata_handle.clone(),
        config_updates,
    );
    let (api, server) = ApiService::new(
        owner.config.config.api.listen,
        health.clone(),
        credential,
        workspace_handle.clone(),
        are.clone(),
    );
    let services: Vec<Box<dyn Service>> = vec![
        Box::new(control.clone()),
        Box::new(metadata),
        Box::new(workspace),
        Box::new(AreService::new(
            workspace_handle.clone(),
            startup_deadline,
            are.clone(),
        )),
        Box::new(api),
    ];
    #[cfg(feature = "test-fixtures")]
    let services = crate::fixtures::with_faults(services)?;
    let services = Arc::new(Mutex::new(Registry::new(services)?));
    let startup_services = Arc::clone(&services);
    let interrupted = !owner.prior.clean_shutdown;
    let mut startup = tokio::task::spawn_blocking(move || {
        startup_services
            .lock()
            .unwrap()
            .start_all(interrupted, startup_deadline)
    });
    let mut serving = Box::pin(control.serve(&health, &services, &mut owner.config, &owner.home));
    let mut api_task = tokio::spawn(server);
    let mut api_failed = false;
    let mut starting = true;
    let shutdown_request = loop {
        tokio::select! {
            result = &mut startup, if starting => {
                starting = false;
                let ready = result
                    .map_err(|e| Error::critical(format!("service startup task: {e}")))
                    .and_then(|started| started)
                    .and_then(|mut causes| {
                        causes.extend(workspace_handle.causes());
                        causes.extend(metadata_handle.causes());
                        health.publish_ready(causes)
                    });
                if let Err(error) = ready {
                    break Err(error);
                }
                tracing::info!(home = %owner.home.path.display(), "instance ownership acquired");
                if interrupted {
                    tracing::warn!("interrupted prior run detected");
                }
            }
            _ = interrupt.recv() => break Ok(None),
            _ = terminate.recv() => break Ok(None),
            error = are.failure(), if !starting => break Err(error),
            result = &mut serving => break result.map(Some),
            result = &mut api_task => {
                api_failed = true;
                break Err(api_exit(result));
            }
        }
    };
    drop(serving);
    // Normal shutdown leaves metadata available until the ARE drains.
    let deadline = if starting {
        metadata_handle.cancel();
        Instant::now() + startup_grace
    } else {
        Instant::now() + Duration::from_secs(u64::from(owner.config.config.shutdown.grace_seconds))
    };
    if api_failed {
        health.fail_closed(ServiceCause {
            service: crate::api::NAME,
            code: ErrorCode::CriticalFailure,
            resource_id: None,
        })?;
    } else {
        health.begin_stop()?;
    }
    control.drain_credentials(deadline).await;
    if starting {
        finish_service_task(startup, deadline, "startup").await??;
    }
    let (stop_stream, serving_error) = match shutdown_request {
        Ok(stream) => (stream, None),
        Err(error) => (None, Some(error)),
    };
    let stopping_services = Arc::clone(&services);
    let stop =
        tokio::task::spawn_blocking(move || stopping_services.lock().unwrap().stop_all(deadline));
    let outcome = finish_service_task(stop, deadline, "service stop").await?;
    // An unknown dependent may have stopped registry teardown before control.
    let control_cleanup = control.stop(deadline);
    if outcome == StopOutcome::Unknown || health.active_count() != 0 {
        // Unresolved work may still own SQLite or an admission permit.
        eprintln!("critical_failure: service outcome or admitted work is unresolved");
        std::process::exit(4);
    }
    // The prior dirty marker remains until every authoritative outcome is known.
    let result = if let Some(error) = serving_error {
        Err(error)
    } else if let Err(error) = control_cleanup {
        Err(error)
    } else if Instant::now() >= deadline {
        Err(Error::deadline_expired("shutdown deadline expired"))
    } else {
        #[cfg(feature = "test-fixtures")]
        crate::fixtures::before_clean_commit();
        state::finish_run(&owner.home.state_path(), deadline)
    };
    health.finish_stop(result.is_ok())?;
    drop(services);
    drop(owner);
    if let Some(stream) = stop_stream
        && let Err(error) = control::finish_stop(stream, &result, &health).await
    {
        tracing::warn!(code = %error.code, message = %error.message, "stop response failed");
    }
    result
}

// Blocking lifecycle hooks can still own the registry. Exit on timeout to
// release OS ownership while preserving the dirty marker.
async fn finish_service_task<T>(
    task: tokio::task::JoinHandle<T>,
    deadline: Instant,
    phase: &str,
) -> Result<T, Error> {
    let Ok(result) = tokio::time::timeout_at(deadline.into(), task).await else {
        eprintln!("deadline_expired: shutdown deadline expired during {phase}");
        std::process::exit(4);
    };
    let task_name = if phase == "startup" {
        "service startup"
    } else {
        phase
    };
    result.map_err(|e| Error::critical(format!("{task_name} task: {e}")))
}

fn api_exit(result: Result<Result<(), Error>, tokio::task::JoinError>) -> Error {
    match result {
        Ok(Ok(())) => Error::critical("API listener exited unexpectedly"),
        Ok(Err(error)) => error,
        Err(error) => Error::critical(format!("API task: {error}")),
    }
}
