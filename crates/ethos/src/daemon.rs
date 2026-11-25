use ethos_core::{Error, config, home::Home, state};
use std::fs::File;
use tokio::signal::unix::{SignalKind, signal};

struct Owner {
    home: Home,
    _lock: File,
}

impl Owner {
    fn acquire(home: Home) -> Result<Self, Error> {
        home.validate()?;
        let lock = home.lock()?;
        config::load(&home.path.join("config.toml"))?;
        state::inspect(&home.path.join("state.sqlite"))?;
        Ok(Self { home, _lock: lock })
    }
}

pub async fn run(home: Home) -> Result<(), Error> {
    let mut interrupt = signal(SignalKind::interrupt())
        .map_err(|e| Error::new("critical_failure", format!("SIGINT handler: {e}")))?;
    let mut terminate = signal(SignalKind::terminate())
        .map_err(|e| Error::new("critical_failure", format!("SIGTERM handler: {e}")))?;
    let owner = Owner::acquire(home)?;
    tracing::info!(home = %owner.home.path.display(), "instance ownership acquired");
    tokio::select! {
        _ = interrupt.recv() => {},
        _ = terminate.recv() => {},
    }
    drop(owner);
    Ok(())
}
