//! Bounded blocking access to one workspace owner and SQLite connection.

use super::owner::WorkspaceOwner;
use ethos_core::{Error, ErrorCode};
use std::{
    sync::{Arc, Condvar, Mutex},
    time::Instant,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

const MAX_ACCEPTED_OPERATIONS: usize = 16;

/// One workspace's owner, bounded work, and shutdown tracking.
pub struct WorkspaceCell {
    id: super::WorkspaceId,
    owner: Mutex<Option<WorkspaceOwner>>,
    pending: Mutex<usize>,
    drained: Condvar,
    capacity: Arc<Semaphore>,
}

impl WorkspaceCell {
    pub(super) fn new(owner: WorkspaceOwner) -> Self {
        Self {
            id: owner.manifest().id,
            owner: Mutex::new(Some(owner)),
            pending: Mutex::new(0),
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
            let mut pending = self.pending.lock().map_err(|_| poisoned())?;
            if self.capacity.is_closed() {
                return Err(closing());
            }
            *pending += 1;
            Accepted(Arc::clone(self))
        };
        tokio::task::spawn_blocking(move || {
            // Move the full guard into the task so dropping queued work also releases capacity.
            let _permit = permit;
            let accepted = accepted;
            let mut guard = accepted.0.owner.lock().map_err(|_| poisoned())?;
            let owner = guard
                .as_mut()
                .ok_or_else(|| Error::unavailable("workspace is closed"))?;
            operation(owner)
        })
        .await
        .map_err(|error| Error::critical(format!("workspace operation task: {error}")))?
    }

    /// Number of accepted operations, including those waiting for this owner.
    pub fn pending_count(&self) -> Result<usize, Error> {
        Ok(*self.pending.lock().map_err(|_| poisoned())?)
    }

    pub(super) fn close_admission(&self) {
        // Drain and close lock pending after this, so they observe every task
        // that passed the final is_closed check inside that lock.
        self.capacity.close();
    }

    pub(super) fn drain(&self, deadline: Instant) -> Result<(), Error> {
        let pending = self.pending.lock().map_err(|_| poisoned())?;
        let (pending, _) = self
            .drained
            .wait_timeout_while(
                pending,
                deadline.saturating_duration_since(Instant::now()),
                |count| *count != 0,
            )
            .map_err(|_| poisoned())?;
        if *pending != 0 {
            return Err(Error::deadline_expired(
                "workspace operations did not drain",
            ));
        }
        Ok(())
    }

    pub(super) fn close(&self) -> Result<(), Error> {
        self.close_admission();
        if self.pending_count()? != 0 {
            return Err(Error::critical("workspace still has accepted operations"));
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
        let mut pending = self.0.pending.lock().unwrap();
        *pending -= 1;
        if *pending == 0 {
            self.0.drained.notify_all();
        }
    }
}

fn closing() -> Error {
    Error::unavailable("workspace is closing")
}

fn poisoned() -> Error {
    Error::critical("workspace work state is poisoned")
}
