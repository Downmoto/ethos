//! Agent runtime lifecycle and reconciliation before API startup.

use crate::workspace_service::WorkspaceHandle;
use ethos_core::{
    Error, ErrorCode,
    lifecycle::{Service, ServiceSpec, StopOutcome},
};
use ethos_domain::workspace::owner::WorkspaceOwner;
use std::time::Instant;

pub const NAME: &str = "are";

pub struct AreService {
    workspaces: WorkspaceHandle,
    startup_deadline: Instant,
    ready: bool,
    handle: are::AreHandle,
}

impl AreService {
    pub fn new(
        workspaces: WorkspaceHandle,
        startup_deadline: Instant,
        handle: are::AreHandle,
    ) -> Self {
        Self {
            workspaces,
            startup_deadline,
            ready: false,
            handle,
        }
    }

    async fn reconcile(&self) -> Result<(), Error> {
        for entry in self.workspaces.list()? {
            let Some(cell) = entry.cell else {
                continue;
            };
            cell.run(WorkspaceOwner::recover_turns)
                .await
                .map_err(|error| {
                    Error::new(
                        error.code,
                        format!(
                            "turn recovery for workspace {}: {}",
                            entry.id, error.message
                        ),
                    )
                })?;
        }
        Ok(())
    }
}

impl Service for AreService {
    fn spec(&self) -> ServiceSpec {
        ServiceSpec {
            name: NAME,
            dependencies: &[
                crate::workspace_service::NAME,
                crate::metadata_service::NAME,
            ],
            critical: true,
        }
    }

    fn start(&mut self) -> Result<(), Error> {
        // A workspace can come from another instance even after a clean local stop.
        // The registry runs this hook on a blocking task.
        tokio::runtime::Handle::current().block_on(async {
            tokio::time::timeout_at(self.startup_deadline.into(), self.reconcile())
                .await
                .map_err(|_| Error::new(ErrorCode::DeadlineExpired, "turn recovery timed out"))?
        })?;
        self.ready = true;
        Ok(())
    }

    fn recover(&mut self) -> Result<(), Error> {
        // start already reconciled every available workspace.
        Ok(())
    }

    fn health(&self) -> Result<(), Error> {
        if self.ready && self.handle.healthy() {
            Ok(())
        } else {
            Err(Error::new(
                ErrorCode::Unavailable,
                "agent runtime is offline",
            ))
        }
    }

    fn stop(&mut self, deadline: Instant) -> Result<StopOutcome, Error> {
        self.ready = false;
        tokio::runtime::Handle::current().block_on(self.handle.shutdown(deadline))?;
        Ok(StopOutcome::Completed)
    }
}
