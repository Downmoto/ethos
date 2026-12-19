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
    config::{self, LogLevel, ResolvedConfig},
    health::Health,
    home::Home,
    lifecycle::{Registry, Service, ServiceCause, StopOutcome},
    state::{self, InstanceState},
    token::ActiveCredential,
};
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::signal::unix::{Signal, SignalKind, signal};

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

/// Owned instance and installed signals, ready for the host to configure logging.
pub(crate) struct PreparedRun {
    owner: Owner,
    interrupt: Signal,
    terminate: Signal,
}

impl PreparedRun {
    pub(crate) fn acquire(home: Home) -> Result<Self, Error> {
        let interrupt = signal(SignalKind::interrupt())
            .map_err(|e| Error::new(ErrorCode::CriticalFailure, format!("SIGINT handler: {e}")))?;
        let terminate = signal(SignalKind::terminate())
            .map_err(|e| Error::new(ErrorCode::CriticalFailure, format!("SIGTERM handler: {e}")))?;
        Ok(Self {
            owner: Owner::acquire(home)?,
            interrupt,
            terminate,
        })
    }

    pub(crate) fn logging_level(&self) -> LogLevel {
        self.owner.config.config.logging.level
    }
}

enum StartupEvent {
    Ready,
    Failed(Error),
    Shutdown(Result<Option<tokio::net::UnixStream>, Error>),
}

/// Runs one prepared instance until a signal or control-loop failure begins shutdown.
pub async fn run(prepared: PreparedRun) -> Result<(), Error> {
    let PreparedRun {
        mut owner,
        mut interrupt,
        mut terminate,
    } = prepared;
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
        owner.config.config.ollama.clone(),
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
    let (api, api_handle) = ApiService::new(
        owner.config.config.api.listen,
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
    let mut api_task = tokio::spawn(api_handle.serve(health.clone()));
    let mut api_failed = false;
    let startup_event = tokio::select! {
        result = &mut startup => {
            match result
                .map_err(|e| Error::new(ErrorCode::CriticalFailure, format!("service startup task: {e}")))
                .and_then(|started| started)
                .and_then(|mut causes| {
                    causes.extend(workspace_handle.causes());
                    causes.extend(metadata_handle.causes());
                    health.publish_ready(causes)
                })
            {
                Ok(()) => StartupEvent::Ready,
                Err(error) => StartupEvent::Failed(error),
            }
        }
        result = &mut serving => StartupEvent::Shutdown(result.map(Some)),
        result = &mut api_task => {
            api_failed = true;
            StartupEvent::Shutdown(Err(api_exit(result)))
        }
        _ = interrupt.recv() => StartupEvent::Shutdown(Ok(None)),
        _ = terminate.recv() => StartupEvent::Shutdown(Ok(None)),
    };
    let (shutdown_request, startup_deadline) = match startup_event {
        StartupEvent::Ready => {
            tracing::info!(home = %owner.home.path.display(), "instance ownership acquired");
            if !owner.prior.clean_shutdown {
                tracing::warn!("interrupted prior run detected");
            }
            let request = tokio::select! {
                _ = interrupt.recv() => Ok(None),
                _ = terminate.recv() => Ok(None),
                error = are.failure() => Err(error),
                result = &mut serving => result.map(Some),
                result = &mut api_task => {
                    api_failed = true;
                    Err(api_exit(result))
                },
            };
            (request, None)
        }
        StartupEvent::Shutdown(request) => (request, Some(Instant::now() + startup_grace)),
        StartupEvent::Failed(error) => (Err(error), None),
    };
    drop(serving);
    // During normal shutdown the ARE may still need a fresh metadata snapshot.
    // The metadata stop hook cancels refreshes after the ARE drains.
    if startup_deadline.is_some() {
        metadata_handle.cancel();
    }
    let deadline = startup_deadline.unwrap_or_else(|| {
        Instant::now() + Duration::from_secs(u64::from(owner.config.config.shutdown.grace_seconds))
    });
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
    if startup_deadline.is_some() {
        match tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            &mut startup,
        )
        .await
        {
            Ok(result) => {
                result.map_err(|e| {
                    Error::new(
                        ErrorCode::CriticalFailure,
                        format!("service startup task: {e}"),
                    )
                })??;
            }
            Err(_) => {
                // A blocking service hook cannot be cancelled safely. Process exit
                // releases ownership while leaving the committed dirty marker.
                eprintln!("deadline_expired: shutdown deadline expired during startup");
                std::process::exit(4);
            }
        }
    }
    let (stop_stream, serving_error) = match shutdown_request {
        Ok(stream) => (stream, None),
        Err(error) => (None, Some(error)),
    };
    let stopping_services = Arc::clone(&services);
    let stop =
        tokio::task::spawn_blocking(move || stopping_services.lock().unwrap().stop_all(deadline));
    let outcome = match tokio::time::timeout(
        deadline.saturating_duration_since(Instant::now()),
        stop,
    )
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => {
            return Err(Error::new(
                ErrorCode::CriticalFailure,
                format!("service stop task: {error}"),
            ));
        }
        Err(_) => {
            // A blocked hook still owns the registry. Exit to release OS ownership
            // without recording a clean shutdown.
            eprintln!("deadline_expired: shutdown deadline expired during service stop");
            std::process::exit(4);
        }
    };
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
        Err(Error::new(
            ErrorCode::DeadlineExpired,
            "shutdown deadline expired",
        ))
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

fn api_exit(result: Result<Result<(), Error>, tokio::task::JoinError>) -> Error {
    match result {
        Ok(Ok(())) => Error::new(
            ErrorCode::CriticalFailure,
            "API listener exited unexpectedly",
        ),
        Ok(Err(error)) => error,
        Err(error) => Error::new(ErrorCode::CriticalFailure, format!("API task: {error}")),
    }
}
