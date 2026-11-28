use crate::{Error, ErrorCode};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ServiceCause {
    pub service: &'static str,
    pub code: ErrorCode,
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
                    ErrorCode::CriticalFailure,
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

    pub fn critical_healthy(&self) -> bool {
        self.order.iter().all(|&index| {
            let service = &self.services[index];
            !service.spec().critical || (self.started[index] && service.health().is_ok())
        })
    }

    pub fn start_all(
        &mut self,
        interrupted: bool,
        deadline: Instant,
    ) -> Result<Vec<ServiceCause>, Error> {
        let mut unavailable = HashSet::new();
        let mut causes = Vec::new();
        for position in 0..self.order.len() {
            let index = self.order[position];
            let service = &mut self.services[index];
            let spec = service.spec();
            let name = spec.name;
            if spec
                .dependencies
                .iter()
                .any(|dependency| unavailable.contains(dependency))
            {
                if spec.critical {
                    self.stop_all(deadline);
                    return Err(Error::new(
                        ErrorCode::CriticalFailure,
                        format!("critical service {name} depends on an unavailable service"),
                    ));
                }
                unavailable.insert(name);
                causes.push(ServiceCause {
                    service: name,
                    code: ErrorCode::DependencyUnavailable,
                });
                continue;
            }
            self.started[index] = true;
            let result = service.start().and_then(|()| {
                if interrupted {
                    service.recover()?;
                }
                service.health()
            });
            if let Err(error) = result {
                if spec.critical {
                    self.stop_all(deadline);
                    return Err(Error::new(
                        ErrorCode::CriticalFailure,
                        format!("service {name} failed ({}): {}", error.code, error.message),
                    ));
                }
                match service.stop(deadline) {
                    Ok(StopOutcome::Completed | StopOutcome::Suspended) => {
                        self.started[index] = false;
                        unavailable.insert(name);
                        causes.push(ServiceCause {
                            service: name,
                            code: error.code,
                        });
                    }
                    Ok(StopOutcome::Unknown) | Err(_) => {
                        return Err(Error::new(
                            ErrorCode::CriticalFailure,
                            format!("optional service {name} could not be isolated"),
                        ));
                    }
                }
            }
        }
        Ok(causes)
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
            ErrorCode::CriticalFailure,
            format!("service dependency cycle at {}", spec.name),
        ));
    }
    marks[index] = 1;
    for dependency in spec.dependencies {
        let dependency_index = names.get(dependency).ok_or_else(|| {
            Error::new(
                ErrorCode::CriticalFailure,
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
        stop_outcome: StopOutcome,
    }

    impl Traced {
        fn step(&self, operation: &'static str) -> Result<(), Error> {
            self.events
                .lock()
                .unwrap()
                .push(format!("{operation}:{}", self.spec.name));
            if self.fail_on == Some(operation) {
                Err(Error::new(ErrorCode::Unavailable, operation))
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
            Ok(self.stop_outcome)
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
            stop_outcome: StopOutcome::Completed,
        })
    }

    fn optional(
        name: &'static str,
        dependencies: &'static [&'static str],
        events: &Arc<Mutex<Vec<String>>>,
        fail_on: &'static str,
        stop_outcome: StopOutcome,
    ) -> Box<dyn Service> {
        Box::new(Traced {
            spec: ServiceSpec {
                name,
                dependencies,
                critical: false,
            },
            events: Arc::clone(events),
            fail_on: Some(fail_on),
            stop_outcome,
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
        assert!(!registry.critical_healthy());
        registry.start_all(true, deadline).unwrap();
        assert!(registry.critical_healthy());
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
                "health:control",
                "health:registry",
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
        assert_eq!(error.code, ErrorCode::CriticalFailure);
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

    #[test]
    fn optional_failure_isolates_dependents_and_keeps_unrelated_services() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut registry = Registry::new(vec![
            optional(
                "provider",
                &["control"],
                &events,
                "recover",
                StopOutcome::Completed,
            ),
            optional(
                "research",
                &["provider"],
                &events,
                "start",
                StopOutcome::Completed,
            ),
            traced("metrics", &[], &events, None),
            traced("control", &[], &events, None),
        ])
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let causes = registry.start_all(true, deadline).unwrap();
        assert_eq!(
            causes,
            [
                ServiceCause {
                    service: "provider",
                    code: ErrorCode::Unavailable
                },
                ServiceCause {
                    service: "research",
                    code: ErrorCode::DependencyUnavailable
                }
            ]
        );
        assert_eq!(registry.stop_all(deadline), StopOutcome::Completed);
        let events = events.lock().unwrap();
        assert!(events.contains(&"start:metrics".to_string()));
        assert!(!events.contains(&"start:research".to_string()));
        assert!(events.contains(&"stop:control".to_string()));
    }

    #[test]
    fn critical_dependent_blocks_readiness() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut registry = Registry::new(vec![
            traced("api", &["provider"], &events, None),
            optional(
                "provider",
                &["control"],
                &events,
                "start",
                StopOutcome::Completed,
            ),
            traced("control", &[], &events, None),
        ])
        .unwrap();
        let error = registry
            .start_all(false, Instant::now() + Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::CriticalFailure);
        assert!(error.message.contains("api"));
        let events = events.lock().unwrap();
        assert!(!events.contains(&"start:api".to_string()));
        assert_eq!(events.last().unwrap(), "stop:control");
    }

    #[test]
    fn uncertain_optional_cleanup_fails_closed() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut registry = Registry::new(vec![
            optional(
                "provider",
                &["control"],
                &events,
                "health",
                StopOutcome::Unknown,
            ),
            traced("control", &[], &events, None),
        ])
        .unwrap();
        let error = registry
            .start_all(false, Instant::now() + Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::CriticalFailure);
        assert!(error.message.contains("could not be isolated"));
        assert_eq!(events.lock().unwrap().last().unwrap(), "stop:provider");
    }
}
