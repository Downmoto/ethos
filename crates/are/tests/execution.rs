mod support;
use are::{
    PreparedAgent, limits,
    pipeline::{Middleware, MiddlewareChain},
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
use support::read_request;
use tokio::{
    io::AsyncWriteExt,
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
    exercise_with_estimate(frames, expected_error, inspect_live, None).await
}

async fn exercise_with_estimate(
    frames: &[Value],
    expected_error: Option<&str>,
    inspect_live: bool,
    expected_mini_tokens: Option<u64>,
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
    // Exercise the captured OpenAI estimator over the local fixture transport.
    let openai = Provider::OpenAi(Default::default());
    let (limits_provider, limits_model) = if expected_mini_tokens.is_some() {
        (&openai, "gpt-5.4-mini")
    } else {
        (&provider, "fixture")
    };
    let agent = PreparedAgent {
        definition,
        limits: limits::resolve(
            limits_provider,
            limits_model,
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
    let call = preparing
        .prepare_generation(None, security, &chain, |_| Ok(()))
        .await
        .unwrap();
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
        let (mut socket, body) = read_request(&listener).await;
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
    if let Some(expected) = expected_mini_tokens {
        let estimate: u64 = db
            .query_row(
                "SELECT output_tokens_estimate FROM model_requests",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(estimate, expected);
    }
    let deltas = events(&db, "assistant_delta");
    let finals = events(&db, "assistant_final");
    if expected_error.is_some() {
        let observed: (Option<u64>, Option<u64>) = db
            .query_row(
                "SELECT output_tokens_estimate,output_tokens FROM model_requests",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let bytes = frames
            .iter()
            .filter_map(|f| f["message"]["content"].as_str())
            .map(|s| s.len() as u64)
            .sum::<u64>();
        assert_eq!(
            observed,
            (expected_mini_tokens.or((bytes > 0).then_some(bytes)), None)
        );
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
async fn counts_raw_text_and_reasoning_across_durable_batches() {
    // "secret" and "private" each count once, even though the redacted
    // output has different tokens. Reported usage remains seven.
    let (_, finals) = exercise_with_estimate(&[
        json!({"message":{"thinking":"private","content":"secret"},"done":false}),
        json!({"message":{"content":""},"done":true,"done_reason":"length","prompt_eval_count":15,"eval_count":7})
    ], None, true, Some(2)).await;
    assert_eq!(finals[0]["text"], "[redacted]");

    // Force a flush after seven letters, then complete an eight-letter
    // token before EOF. The lower checkpoint survives stream failure.
    exercise_with_estimate(
        &[
            json!({"message":{"content":"aaaaaaa"},"done":false}),
            json!({"message":{"content":"a"},"done":false}),
        ],
        Some("interrupted"),
        true,
        Some(1),
    )
    .await;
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

#[tokio::test]
async fn summary_and_generation_have_distinct_snapshots_and_usage() {
    compact_conversation(SummaryCase::Valid).await;
}

#[tokio::test]
async fn qwen_estimates_match_recorded_usage_through_compaction() {
    compact_conversation(SummaryCase::Qwen).await;
}

#[tokio::test]
async fn failed_summary_preserves_history_and_never_sends_generation() {
    compact_conversation(SummaryCase::Interrupted).await;
}

#[tokio::test]
async fn rejected_summary_keeps_reported_usage_and_cost_without_replacing_history() {
    compact_conversation(SummaryCase::Blank).await;
}

#[derive(Clone, Copy, PartialEq)]
enum SummaryCase {
    Valid,
    Qwen,
    Interrupted,
    Blank,
}

async fn compact_conversation(case: SummaryCase) {
    use ethos_core::metadata::ModelMetadataSnapshot;
    use ethos_core::metadata_cache::{CachedMetadata, provider::CachedProviderMetadata};
    use model_provider::{metadata::ProviderMetadata, tokens::ChatTokenizer};
    use std::sync::Arc;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = std::env::temp_dir().join(format!("are-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let mut owner = WorkspaceOwner::create(&root, "Compaction").unwrap();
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
    let catalogue = Arc::new(CachedMetadata::new(serde_json::to_vec(&json!({
        "ollama":{"id":"ollama","models":{"fixture":{"id":"fixture","type":"chat","api":{"ollama-chat":{}},
            "cost":{"text":{"input":{"price":1},"output":{"price":2}}}}}}
    })).unwrap(),None,100).unwrap());
    let valid = matches!(case, SummaryCase::Valid | SummaryCase::Qwen);
    // Prompt counts recorded with local qwen3:4b for generation, the summary
    // (two system instructions), and generation using the compacted history.
    let qwen = case == SummaryCase::Qwen;
    let (first, second, inputs) = if qwen {
        (" a".repeat(450), " b".repeat(400), [468_u64, 515, 424])
    } else {
        ("a".repeat(450), "b".repeat(400), [10, 11, 12])
    };
    let metadata = ModelMetadataSnapshot {
        provider: qwen.then(|| {
            Arc::new(
                CachedProviderMetadata::new(
                    &provider,
                    ProviderMetadata {
                        model: "fixture".into(),
                        tokenizer: Some(ChatTokenizer::Qwen3Ollama),
                        native_context_tokens: None,
                        configured_context_tokens: None,
                        observed_context_tokens: None,
                        capabilities: None,
                    },
                    100,
                )
                .unwrap(),
            )
        }),
        catalogue: Some(catalogue.clone()),
        ..Default::default()
    };
    let chain = MiddlewareChain::default();
    let security = Instruction {
        id: "security",
        revision: "1",
        text: "No tools.",
    };
    let run = async |key: &str, text: String| {
        let agent = PreparedAgent {
            definition: definition.clone(),
            limits: limits::resolve(&provider, "fixture", &metadata, 2048, ValueSource::File)
                .unwrap(),
            model_name: "fixture".into(),
            credential: None,
            provider: provider.clone(),
            metadata: metadata.clone(),
        };
        let TurnAdmission::Created(queued) = agent
            .admit(registry.get(id).unwrap(), session, key.into(), text)
            .await
            .unwrap()
        else {
            panic!()
        };
        let preparing = queued.prepare(&chain).await.unwrap();
        let future = preparing.prepare_generation(None, security, &chain, |_| Ok(()));
        fn assert_send(_: &impl Send) {}
        assert_send(&future);
        future.await?.execute().await.unwrap();
        Ok::<(), Error>(())
    };
    let client = async {
        run("one", first.clone()).await.unwrap();
        let result = run("two", second.clone()).await;
        if valid {
            assert!(result.is_ok(), "{result:?}");
        }
        result
    };
    let server = async {
        for (index, reply) in ["previous", "compact", "answer"].into_iter().enumerate() {
            let (mut socket, body) = read_request(&listener).await;
            let (purpose,stored,revision,fallback,price): (String,String,String,u64,u64) = db.query_row(
                "SELECT r.purpose,c.outbound_request_json,r.metadata_revision,
                 json_extract(c.budget_json,'$.limits.fallback.tokens'),json_extract(r.price_json,'$.text.input.price')
                 FROM model_requests r JOIN context_snapshots c ON r.id=c.request_id WHERE r.state IN ('prepared','streaming')",
                [],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).unwrap();
            assert_eq!(stored.as_bytes(), body);
            if qwen {
                let estimate: u64 = db.query_row(
                    "SELECT input_tokens_estimate FROM model_requests WHERE state IN ('prepared','streaming')",
                    [], |row| row.get(0)).unwrap();
                let actual = inputs[index];
                assert!(
                    estimate.abs_diff(actual) <= 5.max(actual / 10),
                    "{purpose} estimated {estimate}, observed {actual}"
                );
            }
            assert_eq!(revision, catalogue.revision());
            assert_eq!((fallback, price), (2048, 1));
            assert_eq!(purpose, if index == 1 { "summary" } else { "generation" });
            let json: Value = serde_json::from_slice(&body).unwrap();
            let messages = json["messages"].as_array().unwrap();
            if index == 1 {
                assert_eq!(messages[1]["content"], context::SUMMARY_PROMPT);
                assert_eq!(messages[messages.len() - 2]["content"], "previous");
                assert_eq!(messages.last().unwrap()["role"], "user");
                assert!(!stored.contains(&second));
            } else if index == 2 {
                assert_eq!(events(&db, "summary_created").len(), 1);
                assert!(!stored.contains("private summary reasoning"));
                assert_eq!(messages[1]["content"], "compact");
                assert_eq!(messages[2]["content"], second);
                assert!(!stored.contains(&first));
            }
            let mut frame = if case == SummaryCase::Interrupted && index == 1 {
                json!({"message":{"content":"incomplete"},"done":false})
            } else {
                json!({"message":{"content":reply},"done":true,"done_reason":"stop","prompt_eval_count":inputs[index],"eval_count":5+index})
            };
            if index == 1 {
                if case == SummaryCase::Blank {
                    frame["message"]["content"] = json!("  ");
                }
                frame["message"]["thinking"] = json!("private summary reasoning");
            }
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n{frame}\n").as_bytes()).await.unwrap();
            if !valid && index == 1 {
                break;
            }
        }
    };
    let (result, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(client, server)
    })
    .await
    .unwrap();
    let reasoning = events(&db, "provider_reasoning");
    assert_eq!(reasoning.len(), 1);
    assert_eq!(reasoning[0]["text"], "private summary reasoning");
    let summary_id: String = db
        .query_row(
            "SELECT id FROM model_requests WHERE purpose='summary'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reasoning[0]["request_id"], summary_id);
    let original = events(&db, "user_input_original");
    assert_eq!(original[0]["text"], first);
    assert_eq!(original[1]["text"], second);
    let replies = events(&db, "assistant_final");
    assert_eq!(replies[0]["text"], "previous");
    if !valid {
        assert_eq!(result.unwrap_err().code, ErrorCode::SummaryFailed);
        assert_eq!(replies.len(), 1);
        assert!(events(&db, "summary_created").is_empty());
        assert_eq!(events(&db, "failure"), [json!({"code":"summary_failed"})]);
        let failed:bool=db.query_row("SELECT r.state='failed' AND s.active_turn_id IS NULL FROM model_requests r JOIN sessions s ON s.id=r.session_id WHERE r.purpose='summary'",[],|r|r.get(0)).unwrap();
        assert!(failed);
        let estimated: u64 = db
            .query_row(
                "SELECT output_tokens_estimate FROM model_requests WHERE purpose='summary'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let text = if case == SummaryCase::Blank {
            "  "
        } else {
            "incomplete"
        };
        assert_eq!(
            estimated,
            ("private summary reasoning".len() + text.len()) as u64
        );
        if case == SummaryCase::Blank {
            let accounted: bool = db
                .query_row(
                    "SELECT input_tokens=11 AND output_tokens=6 AND finish_reason='stop'
                AND cost_basis='provider_usage' AND abs(estimated_cost_usd-0.000023)<1e-12
                FROM model_requests WHERE purpose='summary'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(accounted);
        }
    } else {
        result.unwrap();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[1]["text"], "answer");
        let rows = db.prepare("SELECT purpose,input_tokens,output_tokens FROM model_requests WHERE state='completed' ORDER BY rowid").unwrap()
            .query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,u64>(1)?,r.get::<_,u64>(2)?))).unwrap()
            .collect::<Result<Vec<_>,_>>().unwrap();
        assert_eq!(
            rows,
            [
                ("generation".into(), inputs[0], 5),
                ("summary".into(), inputs[1], 6),
                ("generation".into(), inputs[2], 7)
            ]
        );
    }
    drop(db);
    registry.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
#[ignore = "requires a local ETHOS_TEST_OLLAMA_MODEL and optional ETHOS_TEST_OLLAMA_PORT"]
async fn live_ollama_summary_accounting() {
    let model = std::env::var("ETHOS_TEST_OLLAMA_MODEL").unwrap();
    let port = std::env::var("ETHOS_TEST_OLLAMA_PORT")
        .map(|s| s.parse::<u16>().unwrap())
        .unwrap_or(11434);
    let provider = Provider::Ollama(OllamaProvider {
        base_url: format!("http://127.0.0.1:{port}/v1"),
        ..Default::default()
    });
    let root = std::env::temp_dir().join(format!("are-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let mut owner = WorkspaceOwner::create(&root, "Live").unwrap();
    let id = owner.manifest().id;
    let definition = owner
        .create_agent(AgentSpec {
            name: "Local".into(),
            model: format!("ollama/{model}"),
            options: Default::default(),
            capabilities: vec![],
        })
        .unwrap();
    let session = owner.create_session(None, definition.id).unwrap().id;
    owner.close().unwrap();
    let registry = WorkspaceRegistry::discover(&root).unwrap();
    let chain = MiddlewareChain::default();
    let security = Instruction {
        id: "security",
        revision: "1",
        text: "Keep every response under 30 words. No tools.",
    };
    for (key, prompt) in [
        (
            "one",
            format!(
                "{} Reply only OK.",
                "The project colour is blue. ".repeat(50)
            ),
        ),
        (
            "two",
            format!(
                "{} What is the project colour?",
                "Background information. ".repeat(50)
            ),
        ),
    ] {
        let metadata = Default::default();
        let agent = PreparedAgent {
            definition: definition.clone(),
            limits: limits::resolve(&provider, &model, &metadata, 3328, ValueSource::File).unwrap(),
            model_name: model.clone(),
            credential: None,
            provider: provider.clone(),
            metadata,
        };
        let TurnAdmission::Created(queued) = agent
            .admit(registry.get(id).unwrap(), session, key.into(), prompt)
            .await
            .unwrap()
        else {
            panic!()
        };
        let preparing = queued.prepare(&chain).await.unwrap();
        let call = preparing
            .prepare_generation(None, security, &chain, |_| Ok(()))
            .await
            .unwrap();
        call.execute().await.unwrap();
    }
    let db = Connection::open(root.join(id.to_string()).join("workspace.sqlite")).unwrap();
    let mut stmt = db
        .prepare(
            "SELECT r.purpose,r.input_tokens,r.output_tokens,c.outbound_request_json
        FROM model_requests r JOIN context_snapshots c ON c.request_id=r.id
        WHERE r.state='completed' ORDER BY r.rowid",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, u64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
        ["generation", "summary", "generation"]
    );
    assert!(rows[1].3.contains(context::SUMMARY_PROMPT));
    assert!(!rows[2].3.contains(context::SUMMARY_PROMPT));
    assert_eq!(events(&db, "assistant_final").len(), 2);
    assert_eq!(events(&db, "summary_created").len(), 1);
    for (purpose, input, output, _) in rows {
        assert!(input > 0 && output > 0);
        eprintln!("{purpose} used {input} input and {output} output tokens");
    }
    drop(stmt);
    drop(db);
    registry.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}
