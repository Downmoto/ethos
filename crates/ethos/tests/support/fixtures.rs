//! Process fault fixtures compiled only with the `test-fixtures` feature.

use crate::{control::Control, production_services};
use ethos_core::{
    Error, ErrorCode,
    lifecycle::{Service, ServiceSpec, StopOutcome},
};
use std::time::Instant;

pub fn registered(control: Control) -> Result<Vec<Box<dyn Service>>, Error> {
    let mut services = production_services::registered(control)?;
    match std::env::var("ETHOS_TEST_FAULT") {
        Ok(value) if value == "during_stop" => services.push(Box::new(DeadlineStop)),
        Ok(value) => {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                format!("unknown test fault: {value}"),
            ));
        }
        Err(std::env::VarError::NotPresent) => {}
        Err(error) => return Err(Error::new(ErrorCode::InvalidConfig, error.to_string())),
    }
    Ok(services)
}

struct DeadlineStop;

impl Service for DeadlineStop {
    fn spec(&self) -> ServiceSpec {
        ServiceSpec {
            name: "deadline_stop_fixture",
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

    fn stop(&mut self, deadline: Instant) -> Result<StopOutcome, Error> {
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        Ok(StopOutcome::Unknown)
    }
}
