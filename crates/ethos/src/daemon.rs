use ethos_core::{Error, config, home::Home, state};
use std::fs::File;
use tokio::signal::unix::{SignalKind, signal};

struct Owner {
    home: Home,
    _lock: File,
    prior_clean_shutdown: bool,
}

impl Owner {
    fn acquire(home: Home) -> Result<Self, Error> {
        home.validate()?;
        let lock = home.lock()?;
        config::load(&home.path.join("config.toml"))?;
        let prior = state::begin_run(&home.path.join("state.sqlite"))?;
        Ok(Self {
            home,
            _lock: lock,
            prior_clean_shutdown: prior.clean_shutdown,
        })
    }
}

pub async fn run(home: Home) -> Result<(), Error> {
    let mut interrupt = signal(SignalKind::interrupt())
        .map_err(|e| Error::new("critical_failure", format!("SIGINT handler: {e}")))?;
    let mut terminate = signal(SignalKind::terminate())
        .map_err(|e| Error::new("critical_failure", format!("SIGTERM handler: {e}")))?;
    let owner = Owner::acquire(home)?;
    tracing::info!(home = %owner.home.path.display(), "instance ownership acquired");
    if !owner.prior_clean_shutdown {
        tracing::warn!("interrupted prior run detected");
    }
    tokio::select! {
        _ = interrupt.recv() => {},
        _ = terminate.recv() => {},
    }
    state::finish_run(&owner.home.path.join("state.sqlite"))?;
    drop(owner);
    Ok(())
}
