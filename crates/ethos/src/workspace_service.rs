//! Daemon lifecycle ownership of discovered workspaces.

use ethos_core::{
    Error, ErrorCode,
    lifecycle::{Service, ServiceCause, ServiceSpec, StopOutcome},
};
use ethos_domain::workspace::registry::WorkspaceRegistry;
use ethos_domain::workspace::{WorkspaceId, worker::WorkspaceCell};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const NAME: &str = "workspace_registry";

/// One available or isolated workspace in a registry snapshot.
pub struct WorkspaceEntry {
    pub id: WorkspaceId,
    pub cell: Option<Arc<WorkspaceCell>>,
}

/// Shared read access to child causes after the lifecycle service starts.
#[derive(Clone)]
pub struct WorkspaceHandle(Arc<Mutex<Option<WorkspaceRegistry>>>);

impl WorkspaceHandle {
    /// Snapshots available and isolated workspace IDs for API listing.
    pub fn list(&self) -> Result<Vec<WorkspaceEntry>, Error> {
        let guard = self.0.lock().unwrap();
        let registry = guard
            .as_ref()
            .ok_or_else(|| Error::new(ErrorCode::Unavailable, "workspace registry is closed"))?;
        let mut entries: Vec<_> = registry
            .ids()
            .map(|id| WorkspaceEntry {
                id,
                cell: registry.get(id),
            })
            .collect();
        entries.extend(
            registry
                .issues()
                .iter()
                .filter_map(|issue| issue.resource_id)
                .map(|id| WorkspaceEntry { id, cell: None }),
        );
        entries.sort_by_key(|entry| entry.id);
        Ok(entries)
    }

    /// Resolves one owned workspace without exposing its filesystem path.
    pub fn get(&self, id: WorkspaceId) -> Result<Arc<WorkspaceCell>, Error> {
        let guard = self.0.lock().unwrap();
        let registry = guard
            .as_ref()
            .ok_or_else(|| Error::new(ErrorCode::Unavailable, "workspace registry is closed"))?;
        if let Some(workspace) = registry.get(id) {
            return Ok(workspace);
        }
        if registry
            .issues()
            .iter()
            .any(|issue| issue.resource_id == Some(id))
        {
            return Err(Error::new(
                ErrorCode::DependencyUnavailable,
                "workspace is isolated",
            ));
        }
        Err(Error::new(ErrorCode::NotFound, "workspace was not found"))
    }

    pub fn causes(&self) -> Vec<ServiceCause> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .map(|registry| {
                registry
                    .issues()
                    .iter()
                    .map(|issue| ServiceCause {
                        service: NAME,
                        code: issue.code,
                        resource_id: issue.resource_id.map(|id| id.to_string()),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Critical service that opens children before future API dependents start.
pub struct WorkspaceService {
    root: PathBuf,
    handle: WorkspaceHandle,
}

impl WorkspaceService {
    pub fn new(root: PathBuf) -> (Self, WorkspaceHandle) {
        let handle = WorkspaceHandle(Arc::new(Mutex::new(None)));
        (
            Self {
                root,
                handle: handle.clone(),
            },
            handle,
        )
    }
}

impl Service for WorkspaceService {
    fn spec(&self) -> ServiceSpec {
        ServiceSpec {
            name: NAME,
            dependencies: &["control"],
            critical: true,
        }
    }

    fn start(&mut self) -> Result<(), Error> {
        let registry = WorkspaceRegistry::discover(&self.root)?;
        *self.handle.0.lock().unwrap() = Some(registry);
        Ok(())
    }

    fn recover(&mut self) -> Result<(), Error> {
        Ok(())
    }

    fn health(&self) -> Result<(), Error> {
        if self.handle.0.lock().unwrap().is_some() {
            Ok(())
        } else {
            Err(Error::new(
                ErrorCode::Unavailable,
                "workspace registry is closed",
            ))
        }
    }

    fn stop(&mut self, deadline: Instant) -> Result<StopOutcome, Error> {
        let mut guard = self.handle.0.lock().unwrap();
        if let Some(registry) = guard.as_ref()
            && let Err(error) = registry.drain(deadline)
        {
            // A blocking operation can still own SQLite and its workspace lock.
            // Keep the instance dirty and retain all locks until process exit.
            eprintln!("{error}");
            std::process::exit(4);
        }
        let registry = guard.take();
        drop(guard);
        if let Some(registry) = registry {
            registry.close()?;
        }
        Ok(StopOutcome::Completed)
    }
}
