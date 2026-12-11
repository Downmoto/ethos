//! Publishes one lifecycle snapshot and gates admission to new work.

use crate::{Error, ErrorCode, lifecycle::ServiceCause};
use serde::Serialize;
use std::sync::{Arc, Mutex};

/// Public lifecycle state of an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Starting,
    Ready,
    Degraded,
    Maintenance,
    Stopping,
    Stopped,
    Failed,
}

/// Health data returned by the live status command.
#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub instance_id: String,
    pub run_generation: i64,
    pub config_generation: u64,
    pub state: State,
    pub live: bool,
    pub ready: bool,
    pub admitting: bool,
    pub degraded: Vec<ServiceCause>,
}

struct Inner {
    instance_id: String,
    run_generation: i64,
    config_generation: u64,
    state: State,
    degraded: Vec<ServiceCause>,
    active_admissions: usize,
}

/// Shared lifecycle state and admission gate.
#[derive(Clone)]
pub struct Health(Arc<Mutex<Inner>>);

/// Keeps one admitted operation counted until the guard is dropped.
pub struct Admission(Arc<Mutex<Inner>>);

impl Health {
    /// Creates a starting instance with admission closed and generation zero.
    pub fn new(instance_id: String, run_generation: i64) -> Self {
        Self(Arc::new(Mutex::new(Inner {
            instance_id,
            run_generation,
            config_generation: 0,
            state: State::Starting,
            degraded: Vec::new(),
            active_admissions: 0,
        })))
    }

    /// Reads a consistent snapshot under the admission gate's lock.
    pub fn status(&self) -> Status {
        let inner = self.0.lock().unwrap();
        let ready = matches!(inner.state, State::Ready | State::Degraded);
        Status {
            instance_id: inner.instance_id.clone(),
            run_generation: inner.run_generation,
            config_generation: inner.config_generation,
            state: inner.state,
            live: !matches!(inner.state, State::Stopped | State::Failed),
            ready,
            admitting: ready,
            degraded: inner.degraded.clone(),
        }
    }

    /// Opens admission after startup, retaining any isolated failure causes.
    pub fn publish_ready(&self, degraded: Vec<ServiceCause>) -> Result<(), Error> {
        let mut inner = self.0.lock().unwrap();
        if inner.state != State::Starting {
            return Err(invalid_transition(inner.state));
        }
        inner.state = if degraded.is_empty() {
            State::Ready
        } else {
            State::Degraded
        };
        inner.degraded = degraded;
        Ok(())
    }

    /// Admits new work only while ready or degraded and returns a counting guard.
    pub fn admit(&self) -> Result<Admission, Error> {
        let mut inner = self.0.lock().unwrap();
        if !matches!(inner.state, State::Ready | State::Degraded) {
            return Err(Error::new(ErrorCode::Unavailable, "admission is closed"));
        }
        inner.active_admissions += 1;
        Ok(Admission(Arc::clone(&self.0)))
    }

    /// Counts operations whose admission guards are still alive.
    pub fn active_count(&self) -> usize {
        self.0.lock().unwrap().active_admissions
    }

    /// Closes admission while leaving already admitted work counted.
    pub fn enter_maintenance(&self) -> Result<(), Error> {
        let mut inner = self.0.lock().unwrap();
        if !matches!(inner.state, State::Ready | State::Degraded) {
            return Err(invalid_transition(inner.state));
        }
        inner.state = State::Maintenance;
        Ok(())
    }

    /// Reopens admission only when critical services are healthy.
    pub fn leave_maintenance(&self, critical_healthy: bool) -> Result<(), Error> {
        let mut inner = self.0.lock().unwrap();
        if inner.state != State::Maintenance {
            return Err(invalid_transition(inner.state));
        }
        if !critical_healthy {
            return Err(Error::new(
                ErrorCode::CriticalFailure,
                "critical service health or recovery is unresolved",
            ));
        }
        inner.state = if inner.degraded.is_empty() {
            State::Ready
        } else {
            State::Degraded
        };
        Ok(())
    }

    /// Publishes stopping and closes admission before service shutdown.
    pub fn begin_stop(&self) -> Result<(), Error> {
        self.transition_to_stopping(None)
    }

    /// Closes admission after a critical runtime failure and records its cause.
    pub fn fail_closed(&self, cause: ServiceCause) -> Result<(), Error> {
        self.transition_to_stopping(Some(cause))
    }

    fn transition_to_stopping(&self, cause: Option<ServiceCause>) -> Result<(), Error> {
        let mut inner = self.0.lock().unwrap();
        if matches!(inner.state, State::Stopped | State::Failed) {
            return Err(invalid_transition(inner.state));
        }
        if let Some(cause) = cause {
            inner.degraded.push(cause);
        }
        inner.state = State::Stopping;
        Ok(())
    }

    /// Publishes the final in-memory state after shutdown has resolved.
    pub fn finish_stop(&self, clean: bool) -> Result<(), Error> {
        let mut inner = self.0.lock().unwrap();
        if inner.state != State::Stopping {
            return Err(invalid_transition(inner.state));
        }
        inner.state = if clean { State::Stopped } else { State::Failed };
        Ok(())
    }

    /// Records one successfully applied configuration reload.
    pub fn increment_config_generation(&self) {
        self.0.lock().unwrap().config_generation += 1;
    }

    /// Replaces a service-wide cause while preserving resource causes and admission state.
    pub fn set_service_cause(&self, service: &'static str, code: Option<ErrorCode>) {
        let mut inner = self.0.lock().unwrap();
        inner
            .degraded
            .retain(|cause| cause.service != service || cause.resource_id.is_some());
        if let Some(code) = code {
            inner.degraded.push(ServiceCause {
                service,
                code,
                resource_id: None,
            });
        }
        if matches!(inner.state, State::Ready | State::Degraded) {
            inner.state = if inner.degraded.is_empty() {
                State::Ready
            } else {
                State::Degraded
            };
        }
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.0.lock().unwrap().active_admissions -= 1;
    }
}

fn invalid_transition(state: State) -> Error {
    Error::new(
        ErrorCode::InvalidRequest,
        format!("invalid lifecycle transition from {state:?}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshed_service_causes_preserve_other_causes_and_maintenance() {
        let health = Health::new("instance".into(), 1);
        let workspace = ServiceCause {
            service: "workspace_registry",
            code: ErrorCode::Unavailable,
            resource_id: Some("one".into()),
        };
        health.publish_ready(vec![workspace.clone()]).unwrap();
        health.set_service_cause("model_metadata", Some(ErrorCode::Unavailable));
        assert_eq!(health.status().degraded.len(), 2);
        health.set_service_cause("model_metadata", None);
        assert_eq!(health.status().degraded, vec![workspace]);
        assert_eq!(health.status().state, State::Degraded);
        health.enter_maintenance().unwrap();
        health.set_service_cause("model_metadata", Some(ErrorCode::Unavailable));
        health.set_service_cause("model_metadata", None);
        assert_eq!(health.status().state, State::Maintenance);

        let healthy = Health::new("other".into(), 1);
        healthy.publish_ready(Vec::new()).unwrap();
        healthy.set_service_cause("model_metadata", Some(ErrorCode::Unavailable));
        assert_eq!(healthy.status().state, State::Degraded);
        healthy.set_service_cause("model_metadata", None);
        assert_eq!(healthy.status().state, State::Ready);
    }

    #[test]
    fn maintenance_closes_admission_but_preserves_admitted_work() {
        let health = Health::new("instance".into(), 1);
        assert_eq!(health.status().state, State::Starting);
        assert!(!health.status().ready);
        assert!(health.admit().is_err());
        health.publish_ready(Vec::new()).unwrap();
        let admitted = health.admit().unwrap();
        health.enter_maintenance().unwrap();
        assert_eq!(health.status().state, State::Maintenance);
        assert!(!health.status().admitting);
        assert_eq!(health.active_count(), 1);
        assert!(health.admit().is_err());
        assert!(health.leave_maintenance(false).is_err());
        assert_eq!(health.status().state, State::Maintenance);
        drop(admitted);
        assert_eq!(health.active_count(), 0);
        health.leave_maintenance(true).unwrap();
        assert!(health.status().admitting);
    }

    #[test]
    fn degraded_and_stopping_status_are_consistent() {
        let health = Health::new("instance".into(), 4);
        health
            .publish_ready(vec![ServiceCause {
                service: "provider",
                code: ErrorCode::Unavailable,
                resource_id: None,
            }])
            .unwrap();
        health.increment_config_generation();
        let status = health.status();
        assert_eq!(status.state, State::Degraded);
        assert!(status.live && status.ready && status.admitting);
        assert_eq!(status.config_generation, 1);
        assert_eq!(status.degraded[0].service, "provider");
        health.begin_stop().unwrap();
        let stopping = health.status();
        assert!(stopping.live);
        assert!(!stopping.ready && !stopping.admitting);
        health.finish_stop(false).unwrap();
        assert_eq!(health.status().state, State::Failed);
        assert!(!health.status().live);
    }

    #[test]
    fn resource_cause_keeps_readiness_and_identity() {
        let health = Health::new("instance".into(), 1);
        health
            .publish_ready(vec![ServiceCause {
                service: "workspace_registry",
                code: ErrorCode::InvalidConfig,
                resource_id: Some("11111111-1111-1111-1111-111111111111".into()),
            }])
            .unwrap();
        let status = health.status();
        assert_eq!(status.state, State::Degraded);
        assert!(status.ready && status.admitting);
        assert_eq!(
            status.degraded[0].resource_id.as_deref(),
            Some("11111111-1111-1111-1111-111111111111")
        );
    }

    #[test]
    fn critical_runtime_failure_closes_admission_and_records_cause() {
        let health = Health::new("instance".into(), 1);
        health.publish_ready(Vec::new()).unwrap();
        let admitted = health.admit().unwrap();
        health
            .fail_closed(ServiceCause {
                service: "api",
                code: ErrorCode::CriticalFailure,
                resource_id: None,
            })
            .unwrap();
        let status = health.status();
        assert_eq!(status.state, State::Stopping);
        assert!(status.live);
        assert!(!status.ready && !status.admitting);
        assert_eq!(status.degraded[0].service, "api");
        assert!(health.admit().is_err());
        assert_eq!(health.active_count(), 1);
        drop(admitted);
        health.finish_stop(false).unwrap();
        assert_eq!(health.status().state, State::Failed);
    }
}
