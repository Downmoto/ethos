//! Daemon lifecycle ownership of discovered workspaces.

use ethos_core::{
    Error, ErrorCode,
    health::Admission,
    lifecycle::{Service, ServiceCause, ServiceSpec, StopOutcome},
};
use ethos_domain::workspace::owner::WorkspaceOwner;
use ethos_domain::workspace::registry::WorkspaceRegistry;
use ethos_domain::workspace::{WorkspaceId, WorkspaceManifest, worker::WorkspaceCell};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

pub const NAME: &str = "workspace_registry";

/// One available or isolated workspace in a registry snapshot.
pub struct WorkspaceEntry {
    pub id: WorkspaceId,
    pub cell: Option<Arc<WorkspaceCell>>,
}

/// Shared read access to child causes after the lifecycle service starts.
#[derive(Clone)]
pub struct WorkspaceHandle {
    registry: Arc<Mutex<Option<WorkspaceRegistry>>>,
    root: PathBuf,
    creations: Arc<Creations>,
}

struct CreationState {
    accepting: bool,
    pending: usize,
}

struct Creations {
    state: Mutex<CreationState>,
    drained: Condvar,
}

struct CreationGuard(Arc<Creations>);

impl Drop for CreationGuard {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.pending -= 1;
        self.0.drained.notify_all();
    }
}

impl WorkspaceHandle {
    /// Publishes a workspace in tracked blocking work that survives client cancellation.
    pub async fn create(
        &self,
        name: String,
        admission: Admission,
    ) -> Result<WorkspaceManifest, Error> {
        let guard = {
            let mut state = self.creations.state.lock().unwrap();
            if !state.accepting {
                return Err(Error::new(
                    ErrorCode::Unavailable,
                    "workspace registry is closing",
                ));
            }
            state.pending += 1;
            CreationGuard(Arc::clone(&self.creations))
        };
        let root = self.root.clone();
        let registry = Arc::clone(&self.registry);
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let _admission = admission;
            let owner = WorkspaceOwner::create(&root, &name)?;
            let manifest = owner.manifest().clone();
            registry
                .lock()
                .unwrap()
                .as_mut()
                .ok_or_else(|| Error::new(ErrorCode::Unavailable, "workspace registry is closed"))?
                .insert(owner)?;
            Ok(manifest)
        })
        .await
        .map_err(|error| {
            Error::new(
                ErrorCode::CriticalFailure,
                format!("workspace creation task: {error}"),
            )
        })?
    }

    /// Snapshots available and isolated workspace IDs for API listing.
    pub fn list(&self) -> Result<Vec<WorkspaceEntry>, Error> {
        let guard = self.registry.lock().unwrap();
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
        let guard = self.registry.lock().unwrap();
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
        self.registry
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

    fn drain_creations(&self, deadline: Instant) -> Result<(), Error> {
        let mut state = self.creations.state.lock().unwrap();
        state.accepting = false;
        while state.pending != 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::new(
                    ErrorCode::DeadlineExpired,
                    "workspace creations did not drain",
                ));
            }
            state = self
                .creations
                .drained
                .wait_timeout(state, remaining)
                .unwrap()
                .0;
        }
        Ok(())
    }
}

/// Critical service that opens children before future API dependents start.
pub struct WorkspaceService {
    root: PathBuf,
    handle: WorkspaceHandle,
}

impl WorkspaceService {
    pub fn new(root: PathBuf) -> (Self, WorkspaceHandle) {
        let handle = WorkspaceHandle {
            registry: Arc::new(Mutex::new(None)),
            root: root.clone(),
            creations: Arc::new(Creations {
                state: Mutex::new(CreationState {
                    accepting: true,
                    pending: 0,
                }),
                drained: Condvar::new(),
            }),
        };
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
        *self.handle.registry.lock().unwrap() = Some(registry);
        Ok(())
    }

    fn recover(&mut self) -> Result<(), Error> {
        Ok(())
    }

    fn health(&self) -> Result<(), Error> {
        if self.handle.registry.lock().unwrap().is_some() {
            Ok(())
        } else {
            Err(Error::new(
                ErrorCode::Unavailable,
                "workspace registry is closed",
            ))
        }
    }

    fn stop(&mut self, deadline: Instant) -> Result<StopOutcome, Error> {
        if let Err(error) = self.handle.drain_creations(deadline) {
            eprintln!("{error}");
            std::process::exit(4);
        }
        let mut guard = self.handle.registry.lock().unwrap();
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
