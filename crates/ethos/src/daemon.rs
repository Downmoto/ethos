use crate::control::Control;
use ethos_core::{
    Error,
    config::{self, ResolvedConfig},
    health::Health,
    home::Home,
    lifecycle::{Registry, StopOutcome},
    state::{self, InstanceState},
};
use std::fs::File;
use std::time::{Duration, Instant};
use tokio::signal::unix::{SignalKind, signal};

struct Owner {
    home: Home,
    _lock: File,
    config: ResolvedConfig,
    prior: InstanceState,
}

impl Owner {
    fn acquire(home: Home) -> Result<Self, Error> {
        home.validate()?;
        let lock = home.lock()?;
        let config = config::load_with_sources(&home.path.join("config.toml"))?;
        let prior = state::begin_run(&home.path.join("state.sqlite"))?;
        Ok(Self {
            home,
            _lock: lock,
            config,
            prior,
        })
    }
}

pub async fn run(home: Home) -> Result<(), Error> {
    let mut interrupt = signal(SignalKind::interrupt())
        .map_err(|e| Error::new("critical_failure", format!("SIGINT handler: {e}")))?;
    let mut terminate = signal(SignalKind::terminate())
        .map_err(|e| Error::new("critical_failure", format!("SIGTERM handler: {e}")))?;
    let mut owner = Owner::acquire(home)?;
    let health = Health::new(
        owner.prior.instance_id.clone(),
        owner.prior.run_generation + 1,
    );
    let control = Control::new(owner.home.path.join("run/control.sock"));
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
    let result = if let Err(error) = serving {
        Err(error)
    } else if outcome == StopOutcome::Unknown || health.active_count() != 0 {
        Err(Error::new(
            "critical_failure",
            "service outcome or admitted work is unresolved",
        ))
    } else {
        state::finish_run(&owner.home.path.join("state.sqlite"))
    };
    health.finish_stop(result.is_ok())?;
    drop(owner);
    result
}
