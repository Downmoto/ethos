mod support;
use are::{
    AreHandle, Policy, TextPolicy, TurnKey,
    pipeline::{Middleware, MiddlewareChain, ToolResult},
};
use context::Instruction;
use ethos_core::{
    Error, ErrorCode,
    config::{self, ResolvedConfig},
    health::Health,
    home::{Home, Source},
    metadata::{MetadataClient, MetadataRequest},
};
use ethos_domain::workspace::{
    WorkspaceId,
    agent::{AgentOptions, AgentSpec},
    owner::WorkspaceOwner,
    registry::WorkspaceRegistry,
    session::SessionId,
};
use model_provider::generation::{FunctionCall, ModelRequest};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::watch,
    time::{sleep, timeout},
};

const WAIT: Duration = Duration::from_secs(5);

struct Stage;
impl Middleware for Stage {
    fn pre_context(&self, text: String) -> Result<String, Error> {
        if text.contains("private") {
            return Err(Error::new(ErrorCode::InvalidRequest, "rejected"));
        }
        Ok(text)
    }
    fn tool_request(&self, call: &mut FunctionCall) -> Result<(), Error> {
        call.name.push('x');
        Ok(())
    }
    fn tool_result(&self, result: &mut ToolResult) -> Result<(), Error> {
        result.content.push('y');
        Ok(())
    }
}

#[test]
fn reserved_tool_slots_chain_without_dispatch() {
    let mut chain = MiddlewareChain::default();
    chain.push(Stage);
    chain.push(Stage);
    let mut call = FunctionCall {
        id: "id".into(),
        name: "read".into(),
        arguments: "{}".into(),
    };
    chain.tool_request(&mut call).unwrap();
    assert_eq!(call.name, "readxx");
    let mut result = ToolResult {
        call_id: call.id,
        content: "file".into(),
    };
    chain.tool_result(&mut result).unwrap();
    assert_eq!(result.content, "fileyy");
}

struct Current(Arc<AtomicUsize>);
impl Policy for Current {
    fn instructions(&self, _: TurnKey) -> (Option<Instruction<'_>>, Instruction<'_>) {
        let text = if self.0.load(Ordering::SeqCst) == 0 {
            "policy one"
        } else {
            "policy two"
        };
        (
            (self.0.load(Ordering::SeqCst) == 2).then_some(Instruction {
                id: "system",
                revision: "sys-v2",
                text: "System.",
            }),
            Instruction {
                id: "security",
                revision: text,
                text,
            },
        )
    }
    fn authorise(&self, key: TurnKey, request: &ModelRequest) -> Result<(), Error> {
        TextPolicy.authorise(key, request)
    }
}

struct Fixture {
    cell: Arc<ethos_domain::workspace::worker::WorkspaceCell>,
    home: Home,
    handle: AreHandle,
    health: Health,
    listener: TcpListener,
    workspace: WorkspaceId,
    session: SessionId,
    other: SessionId,
    config: watch::Sender<ResolvedConfig>,
    policy: Arc<AtomicUsize>,
    resolutions: Arc<AtomicUsize>,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_options(Default::default()).await
    }

    async fn with_options(options: AgentOptions) -> Self {
        Self::with_middleware(options, Stage).await
    }

    async fn with_middleware(options: AgentOptions, stages: impl Middleware + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let home = Home {
            path: std::env::temp_dir().join(format!("ar-{}", WorkspaceId::generate())),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        let mut active = config::load_with_sources(&home.config_path()).unwrap();
        active.config.ollama.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        active.config.ollama.timeout_seconds = 10;
        active.config.are.fallback_context_tokens = 2048;
        let (config, rx) = watch::channel(active);
        let mut owner = WorkspaceOwner::create(&home.workspaces_path(), "one").unwrap();
        let workspace = owner.manifest().id;
        let agent = owner
            .create_agent(AgentSpec {
                name: "Local".into(),
                model: "ollama/fixture".into(),
                options,
                capabilities: vec![],
            })
            .unwrap();
        let session = owner.create_session(None, agent.id).unwrap().id;
        let other = owner.create_session(None, agent.id).unwrap().id;
        owner.close().unwrap();
        let registry = WorkspaceRegistry::discover(&home.workspaces_path()).unwrap();
        let health = Health::new("test".into(), 1);
        health.publish_ready(vec![]).unwrap();
        let (metadata, mut requests) = MetadataClient::channel();
        let resolutions = Arc::new(AtomicUsize::new(0));
        let count = resolutions.clone();
        tokio::spawn(async move {
            while let Some(MetadataRequest::Resolve { reply, .. }) = requests.recv().await {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = reply.send(Ok(Default::default()));
            }
        });
        let policy = Arc::new(AtomicUsize::new(0));
        let cell = registry.get(workspace).unwrap();
        let handle = AreHandle::new(
            &home,
            rx,
            metadata,
            health.clone(),
            move |id| {
                registry
                    .get(id)
                    .ok_or_else(|| Error::new(ErrorCode::NotFound, "workspace"))
            },
            stages,
            Current(policy.clone()),
        );
        Self {
            cell,
            home,
            handle,
            health,
            listener,
            workspace,
            session,
            other,
            config,
            policy,
            resolutions,
        }
    }

    async fn submit(&self, key: &str, text: &str) -> Result<TurnKey, Error> {
        self.handle
            .submit(self.workspace, self.session, key.into(), text.into())
            .await
    }

    async fn request(&self) -> (BufReader<TcpStream>, Value) {
        let (mut socket, body) = timeout(WAIT, support::read_request(&self.listener))
            .await
            .unwrap();
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n").await.unwrap();
        (socket, serde_json::from_slice(&body).unwrap())
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(
            self.home
                .workspaces_path()
                .join(self.workspace.to_string())
                .join("workspace.sqlite"),
        )
        .unwrap()
    }

    async fn complete_first(&self, input: usize, reply: &str) {
        let first = self.submit("first", &"a".repeat(input)).await.unwrap();
        let (socket, _) = self.request().await;
        finish(socket, reply).await;
        wait_terminal(&self.handle, first).await;
        assert_eq!(self.handle.get(first).await.unwrap().state, "completed");
    }

    async fn start_summary(&self) -> (TurnKey, BufReader<TcpStream>, Value) {
        self.complete_first(1800, "previous").await;
        let turn = self.submit("second", &"b".repeat(1600)).await.unwrap();
        let (socket, body) = self.request().await;
        assert!(body.to_string().contains(context::SUMMARY_PROMPT));
        (turn, socket, body)
    }

    async fn drain(&self) {
        self.handle.shutdown(Instant::now() + WAIT).await.unwrap();
        assert_eq!(self.health.active_count(), 0);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home.path);
    }
}

async fn finish(mut socket: BufReader<TcpStream>, text: &str) {
    let frame = json!({"message":{"content":text},"done":true,"done_reason":"stop","prompt_eval_count":10,"eval_count":3});
    socket
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();
}

#[tokio::test]
async fn admission_replay_follow_resume_and_graceful_drain() {
    let f = Fixture::new().await;
    let (a, b) = tokio::join!(f.submit("key", "one"), f.submit("key", "one"));
    let key = a.unwrap();
    assert_eq!(key, b.unwrap());
    let (mut socket, _) = f.request().await;
    assert_eq!(f.health.active_count(), 1);
    assert_eq!(
        f.submit("key", "changed").await.unwrap_err().code,
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        f.submit("other", "changed").await.unwrap_err().code,
        ErrorCode::SessionBusy
    );
    let wrong = TurnKey {
        session: f.other,
        ..key
    };
    assert!(f.handle.get(wrong).await.is_err());
    assert!(f.handle.cancel(wrong).await.is_err());
    assert!(f.handle.subscribe(wrong, None).await.is_err());
    assert!(f.handle.subscribe(key, Some(0)).await.is_err());
    let mut stream = f.handle.subscribe(key, None).await.unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first.kind, "user_input_original");
    drop(stream);
    let mut stream = f.handle.subscribe(key, Some(first.sequence)).await.unwrap();
    for i in 0..36 {
        let frame = json!({"message":{"thinking":i.to_string(),"content":""},"done":false});
        socket
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }
    socket
        .write_all(b"{\"message\":{\"content\":\"partial\"},\"done\":false}\n")
        .await
        .unwrap();
    let mut last = first.sequence;
    timeout(WAIT, async {
        loop {
            let event = stream.next().await.unwrap().unwrap();
            assert_eq!(event.sequence, last + 1);
            last = event.sequence;
            if event.kind == "assistant_delta" {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(f.handle.get(key).await.unwrap().output, "partial");
    let ((), ()) = tokio::join!(f.drain(), async {
        sleep(Duration::from_millis(20)).await;
        assert!(f.submit("late", "no").await.is_err());
        finish(socket, " end").await;
    });
    let status = f.handle.get(key).await.unwrap();
    assert_eq!(status.output, "partial end");
    assert_eq!(status.state, "completed");
    assert_eq!(status.output_tokens, Some(3));
    let mut replay = f.handle.subscribe(key, None).await.unwrap();
    let mut count = 0;
    while let Some(event) = timeout(WAIT, replay.next()).await.unwrap().unwrap() {
        count += 1;
        assert_eq!(event.sequence, count);
    }
    assert_eq!(count, last + 3);
    let mut done = f.handle.subscribe(key, Some(count)).await.unwrap();
    assert!(done.next().await.unwrap().is_none());
}

#[tokio::test]
async fn cancelled_turn_releases_session_and_rejects_cross_turn_cursor() {
    let f = Fixture::new().await;
    let key = f.submit("key", "cancel").await.unwrap();
    let (_socket, _) = f.request().await;
    let mut stream = f.handle.subscribe(key, None).await.unwrap();
    let cursor = stream.next().await.unwrap().unwrap().sequence;
    f.handle.cancel(key).await.unwrap();
    f.handle.cancel(key).await.unwrap();
    assert_eq!(f.handle.get(key).await.unwrap().state, "cancelled");
    let next = f.submit("next", "again").await.unwrap();
    assert!(f.handle.subscribe(next, Some(cursor)).await.is_err());
    let (socket, _) = f.request().await;
    finish(socket, "ok").await;
    f.drain().await;
}

#[tokio::test]
async fn shutdown_interrupts_a_stalled_provider_and_marks_the_attempt_unknown() {
    let f = Fixture::new().await;
    let key = f.submit("key", "wait").await.unwrap();
    let (mut socket, _) = f.request().await;
    socket
        .write_all(b"{\"message\":{\"content\":\"saved\"},\"done\":false}\n")
        .await
        .unwrap();
    let mut sub = f.handle.subscribe(key, None).await.unwrap();
    timeout(WAIT, async {
        while sub.next().await.unwrap().unwrap().kind != "assistant_delta" {}
    })
    .await
    .unwrap();
    f.handle
        .shutdown(Instant::now() + Duration::from_millis(600))
        .await
        .unwrap();
    let status = f.handle.get(key).await.unwrap();
    assert_eq!(status.state, "interrupted");
    assert_eq!(status.output, "saved");
    assert_eq!(f.health.active_count(), 0);
    let db = rusqlite::Connection::open(
        f.home
            .workspaces_path()
            .join(f.workspace.to_string())
            .join("workspace.sqlite"),
    )
    .unwrap();
    let row: (String, u64, Option<u64>) = db
        .query_row(
            "SELECT state,output_tokens_estimate,output_tokens FROM model_requests",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(row, ("unknown".into(), 2, None));
}

async fn wait_terminal(handle: &AreHandle, key: TurnKey) {
    let mut sub = handle.subscribe(key, None).await.unwrap();
    timeout(WAIT, async { while sub.next().await.unwrap().is_some() {} })
        .await
        .unwrap();
}

#[tokio::test]
async fn rejected_input_stays_private_and_rebuild_refreshes_policy_and_bounds() {
    let f = Fixture::new().await;
    let failed = f.submit("bad", "private").await.unwrap();
    wait_terminal(&f.handle, failed).await;
    assert_eq!(f.handle.get(failed).await.unwrap().state, "failed");
    let mut raw = f.handle.subscribe(failed, None).await.unwrap();
    assert_eq!(
        raw.next().await.unwrap().unwrap().payload["text"],
        "private"
    );
    let first = f.submit("first", &"a".repeat(1800)).await.unwrap();
    let (socket, body) = f.request().await;
    assert!(!body.to_string().contains("private"));
    finish(socket, "prior").await;
    wait_terminal(&f.handle, first).await;
    let second = f.submit("second", &"b".repeat(1600)).await.unwrap();
    let (socket, summary) = f.request().await;
    assert!(!summary.to_string().contains("private"));
    assert!(summary.to_string().contains(context::SUMMARY_PROMPT));
    let before = f.resolutions.load(Ordering::SeqCst);
    f.policy.store(1, Ordering::SeqCst);
    f.config
        .send_modify(|active| active.config.are.fallback_context_tokens = 1720);
    finish(socket, "short").await;
    let (socket, body) = f.request().await;
    assert_eq!(body["messages"][0]["content"], "policy two");
    assert!(!body.to_string().contains("private"));
    let db = rusqlite::Connection::open(
        f.home
            .workspaces_path()
            .join(f.workspace.to_string())
            .join("workspace.sqlite"),
    )
    .unwrap();
    let fallback: u64 = db
        .query_row(
            "SELECT json_extract(c.budget_json, '$.limits.fallback.tokens')
         FROM context_snapshots c JOIN model_requests r ON c.request_id=r.id
         WHERE r.turn_id=?1 AND r.purpose='generation'",
            [second.turn.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fallback, 1720);
    drop(db);
    assert!(f.resolutions.load(Ordering::SeqCst) > before);
    finish(socket, "done").await;
    wait_terminal(&f.handle, second).await;
    f.drain().await;
}

#[tokio::test]
async fn dropping_the_submit_future_preserves_one_execution_and_its_admission() {
    let f = Fixture::new().await;
    // Poll through the spawn, then drop the waiting client before it gets the ID.
    {
        let mut submit = Box::pin(f.submit("lost", "hello"));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(submit.as_mut().poll(cx)))
                .await
                .is_pending()
        );
    }
    let (socket, _) = f.request().await;
    assert_eq!(f.health.active_count(), 1);
    let before = f.resolutions.load(Ordering::SeqCst);
    let key = f.submit("lost", "hello").await.unwrap();
    assert_eq!(f.resolutions.load(Ordering::SeqCst), before);
    f.health.enter_maintenance().unwrap();
    assert_eq!(
        f.submit("later", "hello").await.unwrap_err().code,
        ErrorCode::Unavailable
    );
    finish(socket, "done").await;
    f.drain().await;
    assert_eq!(f.handle.get(key).await.unwrap().output, "done");
}

#[tokio::test]
async fn failed_terminal_commit_retains_the_permit_and_prevents_clean_shutdown() {
    let f = Fixture::new().await;
    let key = f.submit("key", "hello").await.unwrap();
    let (socket, _) = f.request().await;
    let db = rusqlite::Connection::open(
        f.home
            .workspaces_path()
            .join(f.workspace.to_string())
            .join("workspace.sqlite"),
    )
    .unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_terminal BEFORE INSERT ON session_events
        WHEN NEW.kind='turn_state' BEGIN SELECT RAISE(ABORT,'blocked'); END;",
    )
    .unwrap();
    finish(socket, "reply").await;
    let error = timeout(WAIT, f.handle.failure()).await.unwrap();
    assert_eq!(error.code, ErrorCode::CriticalFailure);
    assert!(!f.handle.healthy());
    assert_eq!(f.health.active_count(), 1);
    assert!(!f.handle.get(key).await.unwrap().terminal());
    assert!(f.handle.shutdown(Instant::now() + WAIT).await.is_err());
}

#[tokio::test]
async fn admitted_stream_waits_for_workspace_capacity_without_resending() {
    let f = Fixture::new().await;
    let turn = f.submit("key", "hello").await.unwrap();
    let (socket, _) = f.request().await;
    let (release, blocked) = std::sync::mpsc::channel();
    let (ready, started) = tokio::sync::oneshot::channel();
    let cell = f.cell.clone();
    let mut jobs = tokio::task::JoinSet::new();
    jobs.spawn(async move {
        cell.run(move |_| {
            ready.send(()).unwrap();
            blocked.recv_timeout(WAIT).unwrap();
            Ok(())
        })
        .await
    });
    started.await.unwrap();
    for _ in 1..16 {
        let cell = f.cell.clone();
        jobs.spawn(async move { cell.run(|_| Ok(())).await });
    }
    timeout(WAIT, async {
        while f.cell.pending_count().unwrap() != 16 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        f.handle.get(turn).await.unwrap_err().code,
        ErrorCode::WorkspaceOverloaded
    );
    finish(socket, "answer").await;
    assert!(
        timeout(Duration::from_millis(100), f.handle.failure())
            .await
            .is_err()
    );
    release.send(()).unwrap();
    while let Some(job) = jobs.join_next().await {
        job.unwrap().unwrap();
    }
    f.drain().await;
    let status = f.handle.get(turn).await.unwrap();
    assert_eq!(status.state, "completed");
    assert_eq!(status.output, "answer");
    assert!(
        timeout(Duration::from_millis(10), f.listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn busy_check_precedes_agent_reload_but_follows_replay() {
    let f = Fixture::new().await;
    let key = f.submit("key", "one").await.unwrap();
    let (socket, _) = f.request().await;
    let session = f.session;
    let agent = f
        .cell
        .run(move |owner| Ok(owner.session(session)?.agent_id))
        .await
        .unwrap();
    let path = f
        .home
        .workspaces_path()
        .join(f.workspace.to_string())
        .join("agents")
        .join(format!("{agent}.toml"));
    fs::write(path, "invalid toml").unwrap();
    assert_eq!(f.submit("key", "one").await.unwrap(), key);
    assert_eq!(
        f.submit("key", "changed").await.unwrap_err().code,
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        f.submit("new", "two").await.unwrap_err().code,
        ErrorCode::SessionBusy
    );
    finish(socket, "done").await;
    f.drain().await;
}

#[tokio::test]
async fn oversized_input_remains_auditable_without_blocking_the_next_turn() {
    let f = Fixture::new().await;
    let large = "x".repeat(12000);
    let failed = f.submit("big", &large).await.unwrap();
    wait_terminal(&f.handle, failed).await;
    assert_eq!(
        f.handle
            .get(failed)
            .await
            .unwrap()
            .terminal_cause
            .as_deref(),
        Some("context_overflow")
    );
    let mut events = f.handle.subscribe(failed, None).await.unwrap();
    assert_eq!(events.next().await.unwrap().unwrap().payload["text"], large);
    assert_eq!(events.next().await.unwrap().unwrap().payload["text"], large);
    let next = f.submit("small", "hi").await.unwrap();
    let (socket, body) = f.request().await;
    assert!(!body.to_string().contains(&large));
    assert_eq!(
        body["messages"].as_array().unwrap().last().unwrap()["content"],
        "hi"
    );
    finish(socket, "hello").await;
    f.drain().await;
    assert_eq!(f.handle.get(next).await.unwrap().state, "completed");
    let db = rusqlite::Connection::open(
        f.home
            .workspaces_path()
            .join(f.workspace.to_string())
            .join("workspace.sqlite"),
    )
    .unwrap();
    let omitted:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM context_snapshots c,json_each(c.sources_json) s WHERE c.turn_id=?1 AND json_extract(s.value,'$.decision')='rejected_overflow')",[next.turn.to_string()], |r| r.get(0)).unwrap();
    assert!(omitted);
}

#[tokio::test]
async fn failed_stage_write_is_never_retried_with_a_different_cause() {
    let f = Fixture::new().await;
    let db = rusqlite::Connection::open(
        f.home
            .workspaces_path()
            .join(f.workspace.to_string())
            .join("workspace.sqlite"),
    )
    .unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_original_cause BEFORE INSERT ON session_events
        WHEN NEW.kind='failure' AND json_extract(NEW.payload_json,'$.code')='invalid_request'
        BEGIN SELECT RAISE(ABORT,'blocked'); END;",
    )
    .unwrap();
    let key = f.submit("bad", "private").await.unwrap();
    let error = timeout(WAIT, f.handle.failure()).await.unwrap();
    assert_eq!(error.code, ErrorCode::CriticalFailure);
    assert_eq!(f.handle.get(key).await.unwrap().state, "queued");
    assert_eq!(f.health.active_count(), 1);
    assert!(f.handle.shutdown(Instant::now() + WAIT).await.is_err());
}

#[tokio::test]
async fn invalid_summary_usage_fails_only_the_turn_and_releases_the_session() {
    for (input, cached, output) in [(10, 11, 3), (u64::MAX, 0, 3), (10, 0, u64::MAX)] {
        let f = Fixture::new().await;
        let (turn, mut socket, _) = f.start_summary().await;
        let frame = json!({"message":{"content":"short"},"done":true,"done_reason":"stop",
            "prompt_eval_count":input,"prompt_eval_cached_count":cached,"eval_count":output});
        socket
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        wait_terminal(&f.handle, turn).await;
        assert!(f.handle.healthy());
        assert_eq!(
            f.handle.get(turn).await.unwrap().terminal_cause.as_deref(),
            Some("summary_failed")
        );
        let failed: bool = f
            .db()
            .query_row(
                "SELECT state='failed' AND output_tokens_estimate=2
             AND input_tokens IS NULL AND output_tokens IS NULL AND cached_input_tokens IS NULL
             AND NOT EXISTS(SELECT 1 FROM context_summaries)
             FROM model_requests WHERE purpose='summary'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(failed);
        let next = f.submit("next", "hi").await.unwrap();
        f.handle.cancel(next).await.unwrap();
        f.drain().await;
    }
}

#[tokio::test]
async fn one_large_completed_turn_can_use_part_of_the_default_summary_reserve() {
    for size in [2400, 4800] {
        let f = Fixture::new().await;
        f.complete_first(size, &"z".repeat(800)).await;
        let next = f.submit("next", "hi").await.unwrap();
        let (socket, summary) = f.request().await;
        assert!(summary.to_string().contains(context::SUMMARY_PROMPT));
        let cap = summary["options"]["num_predict"].as_u64().unwrap();
        let input: u64 = summary["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                context::ByteEstimate::message_bytes(m["content"].as_str().unwrap().len() as u64)
            })
            .sum();
        assert!(cap > 0 && cap < 1024);
        assert!(input + cap + are::budget::safety_margin_tokens(2048) <= 2048);
        finish(socket, "gist").await;
        let (socket, body) = f.request().await;
        assert_eq!(body["options"]["num_predict"], 1024);
        assert_eq!(body["messages"][1]["content"], "gist");
        finish(socket, "ok").await;
        f.drain().await;
        assert_eq!(f.handle.get(next).await.unwrap().state, "completed");
    }
}

#[tokio::test]
async fn compaction_preserves_an_explicit_reserve_when_history_cannot_fit() {
    let f = Fixture::with_options(AgentOptions {
        max_output_tokens: Some(1024),
        ..Default::default()
    })
    .await;
    f.complete_first(2400, &"z".repeat(800)).await;
    let next = f.submit("next", "hi").await.unwrap();
    wait_terminal(&f.handle, next).await;
    assert_eq!(
        f.handle.get(next).await.unwrap().terminal_cause.as_deref(),
        Some("context_overflow")
    );
    assert_eq!(
        f.db()
            .query_row("SELECT count(*) FROM model_requests", [], |r| r
                .get::<_, u64>(0))
            .unwrap(),
        1
    );
    f.drain().await;
}

#[tokio::test]
async fn interrupted_summary_keeps_private_text_estimate_without_publishing_it() {
    for cancel in [true, false] {
        let f = Fixture::new().await;
        let (turn, mut socket, _) = f.start_summary().await;
        let db = f.db();
        let text = "partial 🦫";
        let frame = json!({"message":{"content":text},"done":false});
        socket
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        timeout(WAIT, async {
            loop {
                let estimate: Option<u64> = db
                    .query_row(
                        "SELECT output_tokens_estimate FROM model_requests WHERE purpose='summary'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                if estimate == Some((text.len() as u64).div_ceil(4)) {
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        if cancel {
            f.handle.cancel(turn).await.unwrap();
            f.drain().await;
        } else {
            f.handle
                .shutdown(Instant::now() + Duration::from_millis(600))
                .await
                .unwrap();
        }
        let row: (String, u64, Option<u64>) = db
            .query_row(
                "SELECT state,output_tokens_estimate,output_tokens
             FROM model_requests WHERE purpose='summary'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            ("unknown".into(), (text.len() as u64).div_ceil(4), None)
        );
        let mut sub = f.handle.subscribe(turn, None).await.unwrap();
        while let Some(event) = sub.next().await.unwrap() {
            assert!(!matches!(
                event.kind.as_str(),
                "assistant_delta" | "assistant_final" | "provider_reasoning" | "summary_created"
            ));
        }
    }
}

#[tokio::test]
async fn unsupported_tool_preserves_terminal_usage_and_suppresses_later_output() {
    for single_frame in [true, false] {
        let f = Fixture::new().await;
        let turn = f.submit("key", "hello").await.unwrap();
        let (mut socket, _) = f.request().await;
        let tool = json!({"message":{"content":"","tool_calls":[{"function":{"index":0,"name":"unexpected","arguments":{}}}]},"done":false});
        let end = json!({"message":{"content":"hidden"},"done":true,"done_reason":"tool_calls","prompt_eval_count":10,"eval_count":3});
        let frames = if single_frame {
            let mut terminal = end;
            terminal["message"] = tool["message"].clone();
            format!("{terminal}\n")
        } else {
            format!("{tool}\n{end}\n")
        };
        socket.write_all(frames.as_bytes()).await.unwrap();
        f.drain().await;
        let status = f.handle.get(turn).await.unwrap();
        assert_eq!(
            status.terminal_cause.as_deref(),
            Some("unsupported_tool_call")
        );
        assert!(status.output.is_empty());
        let accounted: bool = f
            .db()
            .query_row(
                "SELECT state='failed' AND finish_reason='tool_calls'
                AND input_tokens=10 AND output_tokens=3 AND NOT EXISTS(
                    SELECT 1 FROM session_events
                    WHERE kind IN ('assistant_delta','assistant_final')
                )
             FROM model_requests",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(accounted);
    }
}

#[tokio::test]
async fn non_reducing_summary_is_overflow_with_usage_and_no_replacement() {
    let f = Fixture::new().await;
    let (turn, socket, _) = f.start_summary().await;
    finish(socket, &"x".repeat(2000)).await;
    f.drain().await;
    assert_eq!(
        f.handle.get(turn).await.unwrap().terminal_cause.as_deref(),
        Some("context_overflow")
    );
    let failed: bool = f
        .db()
        .query_row(
            "SELECT failure_code='context_overflow' AND input_tokens=10 AND output_tokens=3
        AND NOT EXISTS(SELECT 1 FROM context_summaries)
        AND NOT EXISTS(SELECT 1 FROM model_requests WHERE turn_id=?1 AND purpose='generation')
        FROM model_requests WHERE purpose='summary'",
            [turn.turn.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(failed);
}

#[tokio::test]
async fn summary_snapshot_traces_each_instruction_and_records_the_wire_limit() {
    let f = Fixture::with_options(AgentOptions {
        instructions: Some("Be brief.".into()),
        ..Default::default()
    })
    .await;
    f.policy.store(2, Ordering::SeqCst);
    let (_, socket, body) = f.start_summary().await;
    let (trace, budget, revision, estimate): (String, String, String, u64) = f
        .db()
        .query_row(
            "SELECT c.sources_json,c.budget_json,t.agent_revision,r.input_tokens_estimate
        FROM context_snapshots c JOIN model_requests r ON c.request_id=r.id
        JOIN turns t ON t.id=r.turn_id WHERE r.purpose='summary'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    let sources: Vec<Value> = serde_json::from_str(&trace).unwrap();
    assert_eq!(sources.len(), body["messages"].as_array().unwrap().len());
    assert_eq!(
        sources
            .iter()
            .map(|s| s["kind"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "system",
            "security",
            "agent",
            "system",
            "effective",
            "final",
            "summary_task"
        ]
    );
    assert_eq!(sources[0]["revision"], "sys-v2");
    assert_eq!(sources[1]["revision"], "policy two");
    assert_eq!(sources[2]["revision"], revision);
    assert_eq!(sources[3]["id"], "summary-prompt");
    assert_eq!(sources[6]["id"], "summary-task");
    for index in [3, 6] {
        assert_eq!(sources[index]["revision"], context::SUMMARY_PROMPT_REVISION);
    }
    assert_eq!(
        sources
            .iter()
            .map(|s| s["selected_tokens"].as_u64().unwrap())
            .sum::<u64>(),
        estimate
    );
    let budget: Value = serde_json::from_str(&budget).unwrap();
    assert_eq!(budget["output_tokens"], 1024);
    assert_eq!(
        budget["effective_output_tokens"],
        body["options"]["num_predict"]
    );
    assert!(budget["effective_output_tokens"].as_u64().unwrap() < 1024);
    finish(socket, "gist").await;
    let (socket, _) = f.request().await;
    finish(socket, "answer").await;
    f.drain().await;
}

#[tokio::test]
async fn cancelled_large_input_remains_auditable_without_blocking_later_turns() {
    let f = Fixture::new().await;
    let input = "a".repeat(4800);
    let cancelled = f.submit("cancel", &input).await.unwrap();
    let (_socket, _) = f.request().await;
    f.handle.cancel(cancelled).await.unwrap();

    for key in ["next", "again"] {
        let turn = f.submit(key, "hi").await.unwrap();
        let (socket, body) = f.request().await;
        assert!(!body.to_string().contains(&input));
        finish(socket, "ok").await;
        wait_terminal(&f.handle, turn).await;
        assert_eq!(f.handle.get(turn).await.unwrap().state, "completed");
        let trace: String = f
            .db()
            .query_row(
                "SELECT sources_json FROM context_snapshots WHERE turn_id=?1",
                [turn.turn.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let sources: Vec<Value> = serde_json::from_str(&trace).unwrap();
        assert!(sources.iter().any(|s| s["decision"] == "cancelled_input"
            && s["origin_turn"] == cancelled.turn.to_string()
            && s["tokens"] == 1205
            && s["selected_tokens"] == 0));
    }
    let mut replay = f.handle.subscribe(cancelled, None).await.unwrap();
    let mut effective = None;
    while let Some(event) = replay.next().await.unwrap() {
        if event.kind == "user_input_effective" {
            effective = Some(event.payload["text"].clone());
        }
    }
    assert_eq!(effective, Some(json!(input)));
    f.drain().await;
}

#[tokio::test]
async fn summary_middleware_can_edit_history_but_cannot_replace_the_task() {
    use ethos_domain::workspace::request::Purpose;
    use model_provider::generation::Message;
    struct Rewrite {
        task: bool,
    }
    impl Middleware for Rewrite {
        fn pre_provider(&self, purpose: Purpose, messages: &mut [Message]) -> Result<(), Error> {
            if matches!(purpose, Purpose::Summary) {
                let mut users = messages.iter_mut().filter_map(|message| match message {
                    Message::User(text) => Some(text),
                    _ => None,
                });
                let target = if self.task {
                    users.next_back()
                } else {
                    users.next()
                };
                *target.unwrap() = "edited".into();
            }
            Ok(())
        }
    }

    let f = Fixture::with_middleware(Default::default(), Rewrite { task: true }).await;
    f.complete_first(1800, "previous").await;
    let turn = f.submit("second", &"b".repeat(1600)).await.unwrap();
    wait_terminal(&f.handle, turn).await;
    assert_eq!(
        f.handle.get(turn).await.unwrap().terminal_cause.as_deref(),
        Some("summary_failed")
    );
    let attempts: u64 = f
        .db()
        .query_row(
            "SELECT count(*) FROM model_requests WHERE turn_id=?1",
            [turn.turn.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attempts, 0);
    f.drain().await;

    let f = Fixture::with_middleware(Default::default(), Rewrite { task: false }).await;
    let (turn, socket, body) = f.start_summary().await;
    let messages = body["messages"].as_array().unwrap();
    assert!(messages.iter().any(|m| m["content"] == "edited"));
    assert_eq!(
        messages.last().unwrap()["content"],
        "Write the concise history summary now."
    );
    finish(socket, "gist").await;
    let (socket, _) = f.request().await;
    finish(socket, "ok").await;
    f.drain().await;
    assert_eq!(f.handle.get(turn).await.unwrap().state, "completed");
}

#[tokio::test]
async fn commits_while_replaying_reach_the_follower_once_in_order() {
    let f = Fixture::new().await;
    let key = f.submit("handoff", "hello").await.unwrap();
    let (socket, _) = f.request().await;
    let mut follower = f.handle.subscribe(key, None).await.unwrap();
    let first = follower.next().await.unwrap().unwrap();
    assert_eq!(first.kind, "user_input_original");
    // Leave the rest of the original page unread while all remaining writes
    // commit and the terminal transition closes the notification sender.
    finish(socket, "answer").await;
    wait_terminal(&f.handle, key).await;
    let mut replay = f.handle.subscribe(key, Some(first.sequence)).await.unwrap();
    timeout(WAIT, async {
        loop {
            let live = follower.next().await.unwrap();
            let durable = replay.next().await.unwrap();
            assert_eq!(json!(live), json!(durable));
            if live.is_none() {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(f.handle.get(key).await.unwrap().state, "completed");
    f.drain().await;
}
