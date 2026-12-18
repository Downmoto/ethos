use are::{
    PreparedAgent, limits,
    pipeline::{Assembly, Middleware, MiddlewareChain},
};
use context::Instruction;
use ethos_core::{Error, ErrorCode, config::ValueSource};
use ethos_domain::workspace::{
    WorkspaceId, agent::AgentSpec, owner::WorkspaceOwner, registry::WorkspaceRegistry,
    turn::TurnAdmission,
};
use model_provider::provider::{OllamaProvider, Provider};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::DirBuilderExt, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::{sleep, timeout},
};

struct Upper;
impl Middleware for Upper {
    fn output(&self, text: String) -> Result<String, Error> {
        Ok(text.to_uppercase())
    }
}

struct Filter;
impl Middleware for Filter {
    fn output(&self, text: String) -> Result<String, Error> {
        if text == "DENY" {
            return Err(Error::new(ErrorCode::InvalidRequest, "output rejected"));
        }
        Ok(text.replace("SECRET", "[redacted]"))
    }
}

fn events(db: &Connection, kind: &str) -> Vec<Value> {
    db.prepare("SELECT payload_json FROM session_events WHERE kind=?1 ORDER BY sequence")
        .unwrap()
        .query_map([kind], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|s| serde_json::from_str(&s.unwrap()).unwrap())
        .collect()
}

async fn exercise(
    frames: &[Value],
    expected_error: Option<&str>,
    inspect_live: bool,
) -> (Vec<Value>, Vec<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = std::env::temp_dir().join(format!("are-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let mut owner = WorkspaceOwner::create(&root, "Stream").unwrap();
    let id = owner.manifest().id;
    let definition = owner
        .create_agent(AgentSpec {
            name: "Local".into(),
            model: "ollama/fixture".into(),
            options: Default::default(),
            capabilities: vec![],
        })
        .unwrap();
    let session = owner.create_session(None, definition.id).unwrap().id;
    owner.close().unwrap();
    let registry = WorkspaceRegistry::discover(&root).unwrap();
    let db = Connection::open(root.join(id.to_string()).join("workspace.sqlite")).unwrap();
    let provider = Provider::Ollama(OllamaProvider {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        timeout_seconds: 5,
        ..Default::default()
    });
    let metadata = Default::default();
    let agent = PreparedAgent {
        definition,
        limits: limits::resolve(
            &provider,
            "fixture",
            &metadata,
            128000,
            ValueSource::Default,
        )
        .unwrap(),
        model_name: "fixture".into(),
        credential: None,
        provider,
        metadata,
    };
    let mut chain = MiddlewareChain::default();
    chain.push(Upper);
    chain.push(Filter);
    let TurnAdmission::Created(queued) = agent
        .admit(
            registry.get(id).unwrap(),
            session,
            "key".into(),
            "hello".into(),
        )
        .await
        .unwrap()
    else {
        panic!()
    };
    let preparing = queued.prepare(&chain).await.unwrap();
    let security = Instruction {
        id: "security",
        revision: "1",
        text: "No tools.",
    };
    let Assembly::Ready(call) = preparing
        .prepare_generation(None, security, &chain, |_| Ok(()))
        .await
        .unwrap()
    else {
        panic!()
    };
    let request_id = call.request_id().to_owned();
    if frames.is_empty() {
        db.execute_batch(
            "CREATE TRIGGER reject_start BEFORE INSERT ON session_events
            WHEN NEW.kind='turn_state' AND json_extract(NEW.payload_json,'$.state')='streaming'
            BEGIN SELECT RAISE(ABORT,'blocked'); END;",
        )
        .unwrap();
    }
    let server = async {
        if frames.is_empty() {
            return;
        }
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut length = None;
        loop {
            let mut header = String::new();
            assert!(socket.read_line(&mut header).await.unwrap() > 0);
            if header == "\r\n" {
                break;
            }
            if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        socket.read_exact(&mut body).await.unwrap();
        let stored: String = db.query_row("SELECT c.outbound_request_json FROM context_snapshots c JOIN model_requests r ON r.id=c.request_id WHERE r.id=?1 AND r.state='streaming'", [&request_id], |r| r.get(0)).unwrap();
        assert_eq!(body, stored.as_bytes());
        let status = if expected_error == Some("context_overflow") {
            "400 Bad Request"
        } else {
            "200 OK"
        };
        socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        for (index, frame) in frames.iter().enumerate() {
            socket
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
            if inspect_live && index == 0 {
                while events(&db, "assistant_delta").is_empty() {
                    sleep(Duration::from_millis(5)).await;
                }
                assert!(events(&db, "assistant_final").is_empty());
            }
        }
    };
    let (result, ()) = timeout(Duration::from_secs(7), async {
        tokio::join!(call.execute(), server)
    })
    .await
    .unwrap();
    assert_eq!(result.err().map(|e| e.code()), expected_error);
    assert!(
        timeout(Duration::from_millis(10), listener.accept())
            .await
            .is_err()
    );
    let (state, cause, request, active): (String,Option<String>,String,Option<String>) = db.query_row(
        "SELECT t.state,t.terminal_cause,r.state,s.active_turn_id FROM turns t JOIN model_requests r ON r.turn_id=t.id JOIN sessions s ON s.id=t.session_id",
        [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(
        state,
        if expected_error.is_some() {
            "failed"
        } else {
            "completed"
        }
    );
    assert_eq!(request, state);
    assert_eq!(cause.as_deref(), expected_error);
    assert!(active.is_none());
    let deltas = events(&db, "assistant_delta");
    let finals = events(&db, "assistant_final");
    if expected_error.is_some() {
        assert!(finals.is_empty());
        assert_eq!(events(&db, "failure"), [json!({"code":expected_error})]);
    } else {
        assert_eq!(
            events(&db, "provider_reasoning"),
            [json!({"text":"private"})]
        );
        let usage: (u64, u64) = db
            .query_row(
                "SELECT input_tokens, output_tokens FROM model_requests",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(usage, (15, 7));
    }
    drop(db);
    registry.close().unwrap();
    fs::remove_dir_all(root).unwrap();
    (deltas, finals)
}

#[tokio::test]
async fn commits_visible_batches_then_finalises_only_on_done() {
    let (deltas, finals) = exercise(&[
        json!({"message":{"thinking":"private","content":"secret"},"done":false}),
        json!({"message":{"content":" 🦫"},"done":true,"done_reason":"length","prompt_eval_count":15,"eval_count":7})
    ],None,true).await;
    assert_eq!(
        deltas,
        [json!({"text":"[redacted]"}), json!({"text":" 🦫"})]
    );
    assert_eq!(
        finals,
        [json!({"text":"[redacted] 🦫","finish_reason":"length","truncated":true})]
    );
}

#[tokio::test]
async fn early_eof_tool_calls_and_rejected_output_retain_only_partial_text() {
    let partial = json!({"message":{"content":"partial"},"done":false});
    for (frame, cause) in [
        (None, "interrupted"),
        (
            Some(
                json!({"message":{"content":"","tool_calls":[{"function":{"index":0,"name":"unexpected","arguments":{}}}]},"done":false}),
            ),
            "unsupported_tool_call",
        ),
        (
            Some(json!({"message":{"content":"deny"},"done":false})),
            "invalid_request",
        ),
    ] {
        let mut frames = vec![partial.clone()];
        frames.extend(frame);
        let (deltas, _) = exercise(&frames, Some(cause), false).await;
        assert_eq!(deltas, [json!({"text":"PARTIAL"})]);
    }
}

#[tokio::test]
async fn provider_rejects_oversized_fallback_without_retry() {
    let (deltas, _) = exercise(
        &[json!({"error":"prompt is longer than the context length"})],
        Some("context_overflow"),
        false,
    )
    .await;
    assert!(deltas.is_empty());
}

#[tokio::test]
async fn failed_stream_claim_releases_the_session_without_sending() {
    let (deltas, _) = exercise(&[], Some("invalid_config"), false).await;
    assert!(deltas.is_empty());
}

#[tokio::test]
async fn large_text_splits_on_utf8_boundaries() {
    use ethos_domain::workspace::turn::MAX_DELTA_BYTES;
    let text = format!("{}🦫", "X".repeat(MAX_DELTA_BYTES - 1));
    let (deltas, _) = exercise(
        &[json!({"message":{"content":text},"done":false})],
        Some("interrupted"),
        false,
    )
    .await;
    assert_eq!(deltas.len(), 2);
    assert_eq!(deltas[1]["text"], "🦫");
    assert_eq!(
        deltas[0]["text"].as_str().unwrap().len(),
        MAX_DELTA_BYTES - 1
    );
}
