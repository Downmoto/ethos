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
    WorkspaceId, agent::AgentSpec, owner::WorkspaceOwner, registry::WorkspaceRegistry,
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
            None,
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
                options: Default::default(),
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
            Stage,
            Current(policy.clone()),
        );
        Self {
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
    let state: String = db
        .query_row("SELECT state FROM model_requests", [], |r| r.get(0))
        .unwrap();
    assert_eq!(state, "unknown");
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
    let first = f.submit("first", &"a".repeat(450)).await.unwrap();
    let (socket, body) = f.request().await;
    assert!(!body.to_string().contains("private"));
    finish(socket, "prior").await;
    wait_terminal(&f.handle, first).await;
    let second = f.submit("second", &"b".repeat(400)).await.unwrap();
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
