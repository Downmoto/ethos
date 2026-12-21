//! Daemon lifecycle ownership of discovered workspaces.

use ethos_core::{
    Error, ErrorCode,
    health::Admission,
    lifecycle::{Service, ServiceCause, ServiceSpec, StopOutcome},
};
use ethos_domain::workspace::owner::WorkspaceOwner;
use ethos_domain::workspace::registry::WorkspaceRegistry;
use ethos_domain::workspace::{WorkspaceId, WorkspaceManifest, worker::WorkspaceCell};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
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
    // Each admitted creation holds a sender until its blocking task exits.
    creations: Arc<Mutex<Option<mpsc::Sender<Infallible>>>>,
}

impl WorkspaceHandle {
    /// Publishes a workspace in tracked blocking work that survives client cancellation.
    pub async fn create(
        &self,
        name: String,
        admission: Admission,
    ) -> Result<WorkspaceManifest, Error> {
        let guard = self
            .creations
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::unavailable("workspace registry is closing"))?;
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
                .ok_or_else(|| Error::unavailable("workspace registry is closed"))?
                .insert(owner)?;
            Ok(manifest)
        })
        .await
        .map_err(|error| Error::critical(format!("workspace creation task: {error}")))?
    }

    /// Snapshots available and isolated workspace IDs for API listing.
    pub fn list(&self) -> Result<Vec<WorkspaceEntry>, Error> {
        let guard = self.registry.lock().unwrap();
        let registry = guard
            .as_ref()
            .ok_or_else(|| Error::unavailable("workspace registry is closed"))?;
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
            .ok_or_else(|| Error::unavailable("workspace registry is closed"))?;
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
        Err(Error::not_found("workspace was not found"))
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
}

/// Critical service that opens children before future API dependents start.
pub struct WorkspaceService {
    handle: WorkspaceHandle,
    drained: mpsc::Receiver<Infallible>,
}

impl WorkspaceService {
    pub fn new(root: PathBuf) -> (Self, WorkspaceHandle) {
        let (creations, drained) = mpsc::channel();
        let handle = WorkspaceHandle {
            registry: Arc::new(Mutex::new(None)),
            root,
            creations: Arc::new(Mutex::new(Some(creations))),
        };
        (
            Self {
                handle: handle.clone(),
                drained,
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
        let registry = WorkspaceRegistry::discover(&self.handle.root)?;
        *self.handle.registry.lock().unwrap() = Some(registry);
        Ok(())
    }

    fn health(&self) -> Result<(), Error> {
        if self.handle.registry.lock().unwrap().is_some() {
            Ok(())
        } else {
            Err(Error::unavailable("workspace registry is closed"))
        }
    }

    fn stop(&mut self, deadline: Instant) -> Result<StopOutcome, Error> {
        self.handle.creations.lock().unwrap().take();
        // Disconnection proves every accepted creation released its guard.
        if let Err(mpsc::RecvTimeoutError::Timeout) = self
            .drained
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            eprintln!("deadline_expired: workspace creations did not drain");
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
