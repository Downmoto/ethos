//! Foreground instance ownership, service startup, and signal-driven shutdown.

use crate::control::Control;
use ethos_core::{
    Error, ErrorCode,
    config::{self, ResolvedConfig},
    health::Health,
    home::Home,
    lifecycle::{Registry, StopOutcome},
    state::{self, InstanceState},
};
use std::fs::File;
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

/// Runs one owned instance until a signal or control-loop failure begins shutdown.
pub async fn run(home: Home) -> Result<(), Error> {
    let mut interrupt = signal(SignalKind::interrupt())
        .map_err(|e| Error::new(ErrorCode::CriticalFailure, format!("SIGINT handler: {e}")))?;
    let mut terminate = signal(SignalKind::terminate())
        .map_err(|e| Error::new(ErrorCode::CriticalFailure, format!("SIGTERM handler: {e}")))?;
    let mut owner = Owner::acquire(home)?;
    let health = Health::new(
        owner.prior.instance_id.clone(),
        owner.prior.run_generation + 1,
    );
    let control = Control::new(owner.home.control_path());
    let mut services = Registry::new(vec![Box::new(control.clone())])?;
    let startup_grace = Duration::from_secs(u64::from(owner.config.config.shutdown.grace_seconds));
    let causes = services.start_all(!owner.prior.clean_shutdown, Instant::now() + startup_grace)?;
    health.publish_ready(causes)?;
    tracing::info!(home = %owner.home.path.display(), "instance ownership acquired");
    if !owner.prior.clean_shutdown {
        tracing::warn!("interrupted prior run detected");
    }
    let serving = tokio::select! {
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
        result = control.serve(&health, &services, &mut owner.config, &owner.home) => result,
    };
    let grace = Duration::from_secs(u64::from(owner.config.config.shutdown.grace_seconds));
    let deadline = Instant::now() + grace;
    health.begin_stop()?;
    let outcome = services.stop_all(deadline);
    // The prior dirty marker remains until every authoritative outcome is known.
    let result = if let Err(error) = serving {
        Err(error)
    } else if outcome == StopOutcome::Unknown || health.active_count() != 0 {
        Err(Error::new(
            ErrorCode::CriticalFailure,
            "service outcome or admitted work is unresolved",
        ))
    } else {
        state::finish_run(&owner.home.state_path())
    };
    health.finish_stop(result.is_ok())?;
    drop(owner);
    result
}
