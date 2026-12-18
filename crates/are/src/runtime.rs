//! Instance-owned turn execution. Client futures only wait for admission or read storage.

use crate::{
    limits,
    pipeline::{Middleware, QueuedTurn, StageError},
    prepare_agent,
};
use context::Instruction;
use ethos_core::{
    Error, ErrorCode,
    config::ResolvedConfig,
    health::{Admission, Health},
    home::Home,
    metadata::MetadataClient,
};
use ethos_domain::workspace::{
    WorkspaceId,
    session::SessionId,
    turn::{EventPage, TurnAdmission, TurnEvent, TurnId, TurnStatus, TurnUpdate},
    worker::WorkspaceCell,
};
use model_provider::{generation::ModelRequest, provider::ProviderId};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, oneshot, watch};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TurnKey {
    pub workspace: WorkspaceId,
    pub session: SessionId,
    pub turn: TurnId,
}

/// Read policy at each build and check the final request after all middleware.
pub trait Policy: Send + Sync {
    fn instructions(&self, key: TurnKey) -> (Option<Instruction<'_>>, Instruction<'_>);
    fn authorise(&self, key: TurnKey, request: &ModelRequest) -> Result<(), Error>;
}

pub struct TextPolicy;
impl Policy for TextPolicy {
    fn instructions(&self, _: TurnKey) -> (Option<Instruction<'_>>, Instruction<'_>) {
        (
            None,
            Instruction {
                id: "ethos-security",
                revision: "text-v1",
                text: "Respond with text only. No tools or external actions are available.",
            },
        )
    }
    fn authorise(&self, _: TurnKey, request: &ModelRequest) -> Result<(), Error> {
        if !request.tools.is_empty() {
            return Err(Error::new(ErrorCode::InvalidRequest, "tools are disabled"));
        }
        Ok(())
    }
}

type Resolve = dyn Fn(WorkspaceId) -> Result<Arc<WorkspaceCell>, Error> + Send + Sync;

#[derive(Default)]
struct Tasks {
    closed: bool,
    count: usize,
    running: HashMap<TurnKey, Arc<Notify>>,
    unresolved: Vec<Admission>,
}

struct Runtime {
    home: Home,
    config: watch::Receiver<ResolvedConfig>,
    metadata: MetadataClient,
    health: Health,
    workspace: Box<Resolve>,
    stages: Box<dyn Middleware>,
    policy: Box<dyn Policy>,
    tasks: Mutex<Tasks>,
    drained: Notify,
    failure: Notify,
    interrupt: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct AreHandle(Arc<Runtime>);

/// Accounts for admission work as well as execution, including a dropped caller.
/// If a task panics or cannot establish a terminal result, retain its permit.
struct Task {
    runtime: Arc<Runtime>,
    permit: Option<Admission>,
    key: Option<TurnKey>,
}
impl Drop for Task {
    fn drop(&mut self) {
        let mut tasks = self.runtime.tasks.lock().unwrap();
        if let Some(key) = self.key {
            tasks.running.remove(&key);
        }
        if let Some(permit) = self.permit.take() {
            tasks.unresolved.push(permit);
            self.runtime.failure.notify_one();
            tasks.closed = true;
        }
        tasks.count -= 1;
        if tasks.count == 0 {
            self.runtime.drained.notify_waiters();
        }
    }
}

fn unavailable() -> Error {
    Error::new(
        ErrorCode::Unavailable,
        "agent runtime is stopping or unavailable",
    )
}

impl AreHandle {
    pub fn new(
        home: &Home,
        config: watch::Receiver<ResolvedConfig>,
        metadata: MetadataClient,
        health: Health,
        workspace: impl Fn(WorkspaceId) -> Result<Arc<WorkspaceCell>, Error> + Send + Sync + 'static,
        stages: impl Middleware + 'static,
        policy: impl Policy + 'static,
    ) -> Self {
        Self(Arc::new(Runtime {
            home: Home {
                path: home.path.clone(),
                source: home.source,
            },
            config,
            metadata,
            health,
            workspace: Box::new(workspace),
            stages: Box::new(stages),
            policy: Box::new(policy),
            tasks: Mutex::default(),
            drained: Notify::new(),
            failure: Notify::new(),
            interrupt: watch::channel(false).0,
        }))
    }

    /// The lifecycle owner must stop dirty when a task cannot confirm its outcome.
    pub async fn failure(&self) -> Error {
        self.0.failure.notified().await;
        Error::new(
            ErrorCode::CriticalFailure,
            "agent runtime could not resolve a turn",
        )
    }

    pub fn healthy(&self) -> bool {
        !self.0.tasks.lock().unwrap().closed
    }

    fn resolve(&self, workspace: WorkspaceId) -> Result<Arc<WorkspaceCell>, Error> {
        let cell = (self.0.workspace)(workspace)?;
        if cell.id() != workspace {
            return Err(Error::new(ErrorCode::NotFound, "workspace mismatch"));
        }
        Ok(cell)
    }

    /// Return once the turn is durable. Dropping the receiver never cancels accepted work.
    pub async fn submit(
        &self,
        workspace: WorkspaceId,
        session: SessionId,
        key: String,
        input: String,
    ) -> Result<TurnKey, Error> {
        if key.trim().is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "idempotency key must not be empty",
            ));
        }
        let permit = self.0.health.admit()?;
        let cell = self.resolve(workspace)?;
        let mut task = {
            let mut tasks = self.0.tasks.lock().unwrap();
            if tasks.closed {
                return Err(unavailable());
            }
            tasks.count += 1;
            Task {
                runtime: self.0.clone(),
                permit: Some(permit),
                key: None,
            }
        };
        let (reply, admitted) = oneshot::channel();
        let runtime = self.0.clone();
        tokio::spawn(async move {
            let mut interrupt = runtime.interrupt.subscribe();
            let admission = runtime
                .admit(&cell, session, key, input, &mut interrupt)
                .await;
            let queued = match admission {
                Err(error) => {
                    task.permit.take();
                    let _ = reply.send(Err(error));
                    return;
                }
                Ok(TurnAdmission::Replay(turn)) => {
                    task.permit.take();
                    let _ = reply.send(Ok(TurnKey {
                        workspace,
                        session,
                        turn,
                    }));
                    return;
                }
                Ok(TurnAdmission::Created(queued)) => queued,
            };
            let key = TurnKey {
                workspace,
                session,
                turn: queued.id(),
            };
            let cancel = Arc::new(Notify::new());
            task.key = Some(key);
            runtime
                .tasks
                .lock()
                .unwrap()
                .running
                .insert(key, cancel.clone());
            let _ = reply.send(Ok(key));
            let outcome = tokio::select! {
                biased;
                // Only a committed cancellation can signal this task.
                _ = cancel.notified() => Ok(()),
                _ = async { let _ = interrupt.wait_for(|stop| *stop).await; } => cell.run_admitted(move |owner| {
                    if !owner.turn_terminal(session,key.turn)? {
                        owner.update_turn(session,key.turn,TurnUpdate::Interrupt)?;
                    }
                    Ok(())
                }).await,
                result = runtime.execute(key, queued) => result,
            };
            if outcome.is_ok() {
                task.permit.take();
            }
        });
        admitted.await.map_err(|_| unavailable())?
    }

    pub async fn get(&self, key: TurnKey) -> Result<TurnStatus, Error> {
        self.resolve(key.workspace)?
            .run(move |o| o.turn(key.session, key.turn))
            .await
    }

    /// Return only after the winning terminal transition is durable.
    pub async fn cancel(&self, key: TurnKey) -> Result<(), Error> {
        let cell = self.resolve(key.workspace)?;
        let runtime = self.0.clone();
        cell.run(move |owner| {
            if !owner.turn_terminal(key.session, key.turn)? {
                owner.update_turn(key.session, key.turn, TurnUpdate::Cancel)?;
            }
            // Keep the wake-up with the accepted write even if the caller disconnects.
            if let Some(stop) = runtime.tasks.lock().unwrap().running.get(&key) {
                stop.notify_one();
            }
            Ok(())
        })
        .await
    }

    pub async fn subscribe(&self, key: TurnKey, after: Option<u64>) -> Result<Subscription, Error> {
        let cell = self.resolve(key.workspace)?;
        let (page, changes) = cell
            .run(move |owner| owner.subscribe_turn(key.session, key.turn, after))
            .await?;
        Ok(Subscription {
            cell,
            key,
            after,
            changes,
            page,
        })
    }

    /// Close admission and leave a bounded reserve for durable interruption.
    pub async fn shutdown(&self, deadline: Instant) -> Result<(), Error> {
        self.0.tasks.lock().unwrap().closed = true;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let reserve = (remaining / 3).min(Duration::from_secs(1));
        if tokio::time::timeout_at((deadline - reserve).into(), self.0.drain())
            .await
            .is_err()
        {
            self.0.interrupt.send_replace(true);
            tokio::time::timeout_at(deadline.into(), self.0.drain())
                .await
                .map_err(|_| Error::new(ErrorCode::DeadlineExpired, "turns did not drain"))?;
        }
        if !self.0.tasks.lock().unwrap().unresolved.is_empty() {
            return Err(Error::new(
                ErrorCode::CriticalFailure,
                "turn outcome unresolved",
            ));
        }
        Ok(())
    }
}

impl Runtime {
    async fn drain(&self) {
        loop {
            let drained = self.drained.notified();
            if self.tasks.lock().unwrap().count == 0 {
                return;
            }
            drained.await;
        }
    }

    async fn admit(
        &self,
        cell: &Arc<WorkspaceCell>,
        session: SessionId,
        key: String,
        input: String,
        interrupt: &mut watch::Receiver<bool>,
    ) -> Result<TurnAdmission<QueuedTurn>, Error> {
        let lookup = cell
            .run(move |owner| {
                if let Some(turn) = owner.check_turn_admission(session, &key, &input)? {
                    return Ok(TurnAdmission::Replay(turn));
                }
                let definition = owner.agent(owner.session(session)?.agent_id)?;
                Ok(TurnAdmission::Created((definition, key, input)))
            })
            .await?;
        let (definition, key, input) = match lookup {
            TurnAdmission::Created(inputs) => inputs,
            TurnAdmission::Replay(turn) => return Ok(TurnAdmission::Replay(turn)),
        };
        let config = self.config.borrow().clone();
        let agent = tokio::select! {
            _=interrupt.wait_for(|stop| *stop)=>return Err(unavailable()),
            result=prepare_agent(&self.home,&config,definition,&self.metadata)=>result?,
        };
        agent.admit(cell.clone(), session, key, input).await
    }

    async fn refresh_agent(&self, agent: &mut crate::PreparedAgent) -> Result<(), Error> {
        let credential = if agent.provider.id() == ProviderId::Ollama {
            agent.credential.clone()
        } else {
            None
        };
        agent.metadata = self
            .metadata
            .resolve(agent.provider.clone(), agent.model_name.clone(), credential)
            .await?;
        let config = self.config.borrow().clone();
        agent.limits = limits::resolve(
            &agent.provider,
            &agent.model_name,
            &agent.metadata,
            config.config.are.fallback_context_tokens,
            config.are_fallback_source,
        )?;
        Ok(())
    }

    /// The pipeline owns failure writes. Only an unresolved outcome fails the runtime.
    async fn execute(&self, key: TurnKey, queued: QueuedTurn) -> Result<(), Error> {
        let mut turn = match queued.prepare_tracked(self.stages.as_ref()).await {
            Ok(turn) => turn,
            Err(error) => return error.outcome(),
        };
        loop {
            let refreshed = self.refresh_agent(turn.agent_mut()).await;
            if let Err(error) = turn.fail_on_error(refreshed, None).await {
                return error.outcome();
            }
            let (system, security) = self.policy.instructions(key);
            match turn
                .prepare_next(system, security, self.stages.as_ref(), |r| {
                    self.policy.authorise(key, r)
                })
                .await
            {
                Err(error) => return error.outcome(),
                Ok(Some(call)) => return call.execute_tracked().await.or_else(StageError::outcome),
                Ok(None) => continue,
            }
        }
    }
}

/// A bounded replay page and a coalescing wake-up. SQLite owns the sequence.
pub struct Subscription {
    cell: Arc<WorkspaceCell>,
    key: TurnKey,
    after: Option<u64>,
    changes: Option<watch::Receiver<()>>,
    page: EventPage,
}

impl Subscription {
    pub async fn next(&mut self) -> Result<Option<TurnEvent>, Error> {
        loop {
            if let Some(event) = self.page.events.pop_front() {
                self.after = Some(event.sequence);
                return Ok(Some(event));
            }
            if !self.page.full {
                if self.page.terminal {
                    return Ok(None);
                }
                self.changes
                    .as_mut()
                    .ok_or_else(unavailable)?
                    .changed()
                    .await
                    .map_err(|_| unavailable())?;
                // Retry the read without another wake-up if this future is dropped.
                self.page.full = true;
            }
            if let Some(changes) = &mut self.changes {
                changes.borrow_and_update();
            }
            let key = self.key;
            let after = self.after;
            self.page = self
                .cell
                .run(move |owner| owner.turn_events(key.session, key.turn, after))
                .await?;
        }
    }
}
