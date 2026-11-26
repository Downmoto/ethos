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
        Ok(Self { services, order })
    }

    pub fn ordered_names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.order
            .iter()
            .map(|&index| self.services[index].spec().name)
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
}
