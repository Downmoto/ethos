use crate::Error;
use std::collections::HashMap;
use std::time::Instant;

#[derive(Clone, Copy)]
pub struct ServiceSpec {
    pub name: &'static str,
    pub dependencies: &'static [&'static str],
    pub critical: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopOutcome {
    Completed,
    Suspended,
    Unknown,
}

pub trait Service {
    fn spec(&self) -> ServiceSpec;
    fn start(&mut self) -> Result<(), Error>;
    fn recover(&mut self) -> Result<(), Error>;
    fn health(&self) -> Result<(), Error>;
    fn stop(&mut self, deadline: Instant) -> Result<StopOutcome, Error>;
}

pub struct Registry {
    services: Vec<Box<dyn Service>>,
    order: Vec<usize>,
    started: Vec<bool>,
}

impl Registry {
    pub fn new(services: Vec<Box<dyn Service>>) -> Result<Self, Error> {
        let mut names = HashMap::new();
        for (index, service) in services.iter().enumerate() {
            let name = service.spec().name;
            if name.is_empty() || names.insert(name, index).is_some() {
                return Err(Error::new(
                    "critical_failure",
                    format!("duplicate or empty service name: {name}"),
                ));
            }
        }

        let mut marks = vec![0u8; services.len()];
        let mut order = Vec::with_capacity(services.len());
        for index in 0..services.len() {
            visit(index, &services, &names, &mut marks, &mut order)?;
        }
        let started = vec![false; services.len()];
        Ok(Self {
            services,
            order,
            started,
        })
    }

    pub fn ordered_names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.order
            .iter()
            .map(|&index| self.services[index].spec().name)
    }

    pub fn start_all(&mut self, interrupted: bool, deadline: Instant) -> Result<(), Error> {
        for position in 0..self.order.len() {
            let index = self.order[position];
            let service = &mut self.services[index];
            let name = service.spec().name;
            self.started[index] = true;
            let result = service.start().and_then(|()| {
                if interrupted {
                    service.recover()?;
                }
                service.health()
            });
            if let Err(error) = result {
                self.stop_all(deadline);
                return Err(Error::new(
                    "critical_failure",
                    format!("service {name} failed ({}): {}", error.code, error.message),
                ));
            }
        }
        Ok(())
    }

    pub fn stop_all(&mut self, deadline: Instant) -> StopOutcome {
        let mut outcome = StopOutcome::Completed;
        for &index in self.order.iter().rev() {
            if !self.started[index] {
                continue;
            }
            if Instant::now() >= deadline {
                return StopOutcome::Unknown;
            }
            match self.services[index].stop(deadline) {
                Ok(StopOutcome::Completed) => self.started[index] = false,
                Ok(StopOutcome::Suspended) => {
                    self.started[index] = false;
                    if outcome == StopOutcome::Completed {
                        outcome = StopOutcome::Suspended;
                    }
                }
                Ok(StopOutcome::Unknown) | Err(_) => return StopOutcome::Unknown,
            }
        }
        outcome
    }
}

fn visit(
    index: usize,
    services: &[Box<dyn Service>],
    names: &HashMap<&'static str, usize>,
    marks: &mut [u8],
    order: &mut Vec<usize>,
) -> Result<(), Error> {
    if marks[index] == 2 {
        return Ok(());
    }
    let spec = services[index].spec();
    if marks[index] == 1 {
        return Err(Error::new(
            "critical_failure",
            format!("service dependency cycle at {}", spec.name),
        ));
    }
    marks[index] = 1;
    for dependency in spec.dependencies {
        let dependency_index = names.get(dependency).ok_or_else(|| {
            Error::new(
                "critical_failure",
                format!(
                    "service {} depends on unknown service {dependency}",
                    spec.name
                ),
            )
        })?;
        visit(*dependency_index, services, names, marks, order)?;
    }
    marks[index] = 2;
    order.push(index);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct Fake(ServiceSpec);

    impl Service for Fake {
        fn spec(&self) -> ServiceSpec {
            self.0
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
            Ok(StopOutcome::Completed)
        }
    }

    fn fake(name: &'static str, dependencies: &'static [&'static str]) -> Box<dyn Service> {
        Box::new(Fake(ServiceSpec {
            name,
            dependencies,
            critical: true,
        }))
    }

    #[test]
    fn sorts_dependencies_before_dependents() {
        let registry = Registry::new(vec![
            fake("api", &["registry"]),
            fake("registry", &["control"]),
            fake("control", &[]),
        ])
        .unwrap();
        assert_eq!(
            registry.ordered_names().collect::<Vec<_>>(),
            ["control", "registry", "api"]
        );
    }

    #[test]
    fn rejects_duplicate_unknown_and_cyclic_dependencies() {
        assert!(Registry::new(vec![fake("", &[])]).is_err());
        assert!(Registry::new(vec![fake("one", &[]), fake("one", &[])]).is_err());
        assert!(Registry::new(vec![fake("one", &["missing"])]).is_err());
        assert!(Registry::new(vec![fake("one", &["two"]), fake("two", &["one"])]).is_err());
    }

    struct Traced {
        spec: ServiceSpec,
        events: Arc<Mutex<Vec<String>>>,
        fail_on: Option<&'static str>,
    }

    impl Traced {
        fn step(&self, operation: &'static str) -> Result<(), Error> {
            self.events
                .lock()
                .unwrap()
                .push(format!("{operation}:{}", self.spec.name));
            if self.fail_on == Some(operation) {
                Err(Error::new("fixture_failure", operation))
            } else {
                Ok(())
            }
        }
    }

    impl Service for Traced {
        fn spec(&self) -> ServiceSpec {
            self.spec
        }
        fn start(&mut self) -> Result<(), Error> {
            self.step("start")
        }
        fn recover(&mut self) -> Result<(), Error> {
            self.step("recover")
        }
        fn health(&self) -> Result<(), Error> {
            self.step("health")
        }
        fn stop(&mut self, _: Instant) -> Result<StopOutcome, Error> {
            self.step("stop")?;
            Ok(StopOutcome::Completed)
        }
    }

    fn traced(
        name: &'static str,
        dependencies: &'static [&'static str],
        events: &Arc<Mutex<Vec<String>>>,
        fail_on: Option<&'static str>,
    ) -> Box<dyn Service> {
        Box::new(Traced {
            spec: ServiceSpec {
                name,
                dependencies,
                critical: true,
            },
            events: Arc::clone(events),
            fail_on,
        })
    }

    #[test]
    fn recovers_before_dependents_and_stops_in_reverse_order() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut registry = Registry::new(vec![
            traced("api", &["registry"], &events, None),
            traced("registry", &["control"], &events, None),
            traced("control", &[], &events, None),
        ])
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        registry.start_all(true, deadline).unwrap();
        assert_eq!(registry.stop_all(deadline), StopOutcome::Completed);
        assert_eq!(
            *events.lock().unwrap(),
            [
                "start:control",
                "recover:control",
                "health:control",
                "start:registry",
                "recover:registry",
                "health:registry",
                "start:api",
                "recover:api",
                "health:api",
                "stop:api",
                "stop:registry",
                "stop:control",
            ]
        );
    }

    #[test]
    fn failed_recovery_stops_started_services() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut registry = Registry::new(vec![
            traced("api", &["registry"], &events, None),
            traced("registry", &["control"], &events, Some("recover")),
            traced("control", &[], &events, None),
        ])
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let error = registry.start_all(true, deadline).unwrap_err();
        assert_eq!(error.code, "critical_failure");
        assert!(error.message.contains("registry"));
        assert_eq!(
            *events.lock().unwrap(),
            [
                "start:control",
                "recover:control",
                "health:control",
                "start:registry",
                "recover:registry",
                "stop:registry",
                "stop:control",
            ]
        );
    }

    #[test]
    fn uncertain_stop_keeps_dependencies_running() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut registry = Registry::new(vec![
            traced("api", &["control"], &events, Some("stop")),
            traced("control", &[], &events, None),
        ])
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        registry.start_all(false, deadline).unwrap();
        assert_eq!(registry.stop_all(deadline), StopOutcome::Unknown);
        assert_eq!(events.lock().unwrap().last().unwrap(), "stop:api");
    }
}
