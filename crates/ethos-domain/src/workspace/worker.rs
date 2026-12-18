//! Bounded blocking access to one workspace owner and SQLite connection.

use super::owner::WorkspaceOwner;
use ethos_core::{Error, ErrorCode};
use std::{
    sync::{Arc, Condvar, Mutex},
    time::Instant,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

const MAX_ACCEPTED_OPERATIONS: usize = 16;

struct WorkState {
    accepting: bool,
    pending: usize,
}

/// One workspace's owner, bounded work, and shutdown tracking.
pub struct WorkspaceCell {
    id: super::WorkspaceId,
    owner: Mutex<Option<WorkspaceOwner>>,
    state: Mutex<WorkState>,
    drained: Condvar,
    capacity: Arc<Semaphore>,
}

impl WorkspaceCell {
    pub(super) fn new(owner: WorkspaceOwner) -> Self {
        Self {
            id: owner.manifest().id,
            owner: Mutex::new(Some(owner)),
            state: Mutex::new(WorkState {
                accepting: true,
                pending: 0,
            }),
            drained: Condvar::new(),
            capacity: Arc::new(Semaphore::new(MAX_ACCEPTED_OPERATIONS)),
        }
    }

    pub fn id(&self) -> super::WorkspaceId {
        self.id
    }

    /// Acquires queue capacity before spawning; accepted work survives caller cancellation.
    pub async fn run<T, F>(self: &Arc<Self>, operation: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&mut WorkspaceOwner) -> Result<T, Error> + Send + 'static,
    {
        let permit = self
            .capacity
            .clone()
            .try_acquire_owned()
            .map_err(|error| match error {
                TryAcquireError::NoPermits => Error::new(
                    ErrorCode::WorkspaceOverloaded,
                    "workspace operation queue is full",
                ),
                TryAcquireError::Closed => closing(),
            })?;
        self.dispatch(permit, operation).await
    }

    /// Already admitted turns wait in FIFO order. Their runtime owns cancellation
    /// and the shutdown deadline. No blocking task is spawned while waiting.
    pub async fn run_admitted<T, F>(self: &Arc<Self>, operation: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&mut WorkspaceOwner) -> Result<T, Error> + Send + 'static,
    {
        let permit = self
            .capacity
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| closing())?;
        self.dispatch(permit, operation).await
    }

    async fn dispatch<T, F>(
        self: &Arc<Self>,
        permit: OwnedSemaphorePermit,
        operation: F,
    ) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&mut WorkspaceOwner) -> Result<T, Error> + Send + 'static,
    {
        let accepted = {
            let mut state = self.state.lock().map_err(|_| poisoned())?;
            if !state.accepting {
                return Err(closing());
            }
            state.pending += 1;
            Accepted(Arc::clone(self))
        };
        tokio::task::spawn_blocking(move || {
            // Move the full guard into the task so dropping queued work also releases capacity.
            let _permit = permit;
            let accepted = accepted;
            accepted.0.with_owner(operation)
        })
        .await
        .map_err(|error| {
            Error::new(
                ErrorCode::CriticalFailure,
                format!("workspace operation task: {error}"),
            )
        })?
    }

    /// Number of accepted operations, including those waiting for this owner.
    pub fn pending_count(&self) -> Result<usize, Error> {
        Ok(self.state.lock().map_err(|_| poisoned())?.pending)
    }

    /// Runs a synchronous operation while holding only this workspace's owner.
    /// Call from blocking work, never from an async runtime thread.
    fn with_owner<T>(
        &self,
        operation: impl FnOnce(&mut WorkspaceOwner) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut guard = self.owner.lock().map_err(|_| poisoned())?;
        let owner = guard
            .as_mut()
            .ok_or_else(|| Error::new(ErrorCode::Unavailable, "workspace is closed"))?;
        operation(owner)
    }

    pub(super) fn close_admission(&self) {
        self.state.lock().unwrap().accepting = false;
        self.capacity.close();
    }

    pub(super) fn drain(&self, deadline: Instant) -> Result<(), Error> {
        let mut state = self.state.lock().map_err(|_| poisoned())?;
        while state.pending != 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::new(
                    ErrorCode::DeadlineExpired,
                    "workspace operations did not drain",
                ));
            }
            state = self
                .drained
                .wait_timeout(state, remaining)
                .map_err(|_| poisoned())?
                .0;
        }
        Ok(())
    }

    pub(super) fn close(&self) -> Result<(), Error> {
        self.close_admission();
        if self.state.lock().map_err(|_| poisoned())?.pending != 0 {
            return Err(Error::new(
                ErrorCode::CriticalFailure,
                "workspace still has accepted operations",
            ));
        }
        let mut guard = self.owner.lock().map_err(|_| poisoned())?;
        if let Some(owner) = guard.take() {
            owner.close()?;
        }
        Ok(())
    }
}

struct Accepted(Arc<WorkspaceCell>);

impl Drop for Accepted {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.pending -= 1;
        if state.pending == 0 {
            self.0.drained.notify_all();
        }
    }
}

fn closing() -> Error {
    Error::new(ErrorCode::Unavailable, "workspace is closing")
}

fn poisoned() -> Error {
    Error::new(
        ErrorCode::CriticalFailure,
        "workspace work state is poisoned",
    )
}
