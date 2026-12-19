use are::{
    PreparedAgent, limits,
    pipeline::{Assembly, Middleware, MiddlewareChain},
};
use context::Instruction;
use ethos_core::{Error, ErrorCode, config::ValueSource};
use ethos_domain::workspace::{
    WorkspaceId, agent::AgentSpec, owner::WorkspaceOwner, registry::WorkspaceRegistry,
    request::Purpose, turn::TurnAdmission,
};
use model_provider::generation::Message;
use model_provider::provider::Provider;
use rusqlite::Connection;
use std::{fs, os::unix::fs::DirBuilderExt};

const SECURITY: Instruction<'static> = Instruction {
    id: "security",
    revision: "1",
    text: "No tools.",
};

fn prepared_agent(
    definition: &ethos_domain::workspace::agent::AgentDefinition,
    window: u64,
) -> PreparedAgent {
    let provider = Provider::Ollama(Default::default());
    let metadata = Default::default();
    PreparedAgent {
        definition: definition.clone(),
        limits: limits::resolve(
            &provider,
            "fixture",
            &metadata,
            window,
            ValueSource::Default,
        )
        .unwrap(),
        model_name: "fixture".into(),
        credential: None,
        provider,
        metadata,
    }
}

struct Normalise;

impl Middleware for Normalise {
    fn pre_context(&self, input: String) -> Result<String, Error> {
        Ok(input.to_lowercase())
    }
}

struct Filter;

impl Middleware for Filter {
    fn pre_context(&self, original: String) -> Result<String, Error> {
        if original.starts_with("reject") {
            return Err(Error::new(ErrorCode::InvalidRequest, original));
        }
        Ok(original.replace("secret", "[redacted]"))
    }
}

fn filters() -> MiddlewareChain {
    let mut chain = MiddlewareChain::default();
    chain.push(Normalise);
    chain.push(Filter);
    chain
}

#[test]
fn empty_chain_preserves_input() {
    let input = "  Héllo 🦀\n";
    assert_eq!(
        MiddlewareChain::default()
            .pre_context(input.into())
            .unwrap(),
        input
    );
}

#[test]
fn stages_transform_the_previous_output_in_registration_order() {
    assert_eq!(
        filters().pre_context("My SECRET".into()).unwrap(),
        "my [redacted]"
    );
}

#[test]
fn first_error_stops_the_chain_and_preserves_the_stage_error() {
    struct Unreachable;
    impl Middleware for Unreachable {
        fn pre_context(&self, _: String) -> Result<String, Error> {
            panic!("stage ran after rejection")
        }
    }
    let mut chain = filters();
    chain.push(Unreachable);
    let error = chain.pre_context("REJECT secret".into()).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(error.message, "reject secret");
}

#[tokio::test]
async fn only_new_turns_transform_input_and_failures_release_the_session() {
    let root = std::env::temp_dir().join(format!("are-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let mut owner = WorkspaceOwner::create(&root, "Pipeline").unwrap();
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
    let other = owner.create_session(None, definition.id).unwrap().id;
    owner.close().unwrap();
    let registry = WorkspaceRegistry::discover(&root).unwrap();
    let db = Connection::open(root.join(id.to_string()).join("workspace.sqlite")).unwrap();
    let admit = |session, key: &str, text: &str| {
        let agent = prepared_agent(&definition, 8192);
        agent.admit(registry.get(id).unwrap(), session, key.into(), text.into())
    };

    let TurnAdmission::Created(queued) = admit(session, "first", "REJECT secret").await.unwrap()
    else {
        panic!()
    };
    let chain = filters();
    let failed = queued.id();
    assert_eq!(
        queued.prepare(&chain).await.err().unwrap().code,
        ErrorCode::InvalidRequest
    );
    assert!(
        matches!(admit(session, "first", "REJECT secret").await.unwrap(), TurnAdmission::Replay(id) if id == failed)
    );
    let TurnAdmission::Created(queued) = admit(session, "second", "My SECRET").await.unwrap()
    else {
        panic!()
    };
    let preparing = queued.prepare(&chain).await.unwrap();
    assert_eq!(preparing.effective_input(), "my [redacted]");
    assert!(
        matches!(admit(session, "second", "My SECRET").await.unwrap(), TurnAdmission::Replay(id) if id == preparing.id())
    );
    assert_eq!(
        admit(session, "second", "my [redacted]")
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::IdempotencyConflict
    );

    let events = db.prepare(
        "SELECT kind, coalesce(json_extract(payload_json, '$.text'), json_extract(payload_json, '$.code'),
          json_extract(payload_json, '$.state')) FROM session_events WHERE session_id = ?1 ORDER BY sequence"
    ).unwrap().query_map([session.to_string()], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(
        events,
        [
            ("user_input_original", "REJECT secret"),
            ("failure", "invalid_request"),
            ("turn_state", "failed"),
            ("user_input_original", "My SECRET"),
            ("user_input_effective", "my [redacted]"),
            ("turn_state", "preparing"),
        ]
        .map(|(kind, value)| (kind.to_owned(), value.to_owned()))
    );

    let Assembly::Ready(assembled) = preparing.assemble(None, SECURITY).await.unwrap() else {
        panic!("short conversation needs no summary");
    };
    assert!(matches!(assembled.request.messages.as_slice(),
        [Message::System(policy), Message::User(text)] if policy == SECURITY.text && text == "my [redacted]"));
    assert_eq!(
        assembled.input_tokens,
        assembled.budget.required_input_estimate
    );
    assert_eq!(assembled.input_tokens, 8 + 9);
    assert_eq!(
        assembled
            .sources
            .iter()
            .filter(|s| s["decision"] == "original_input")
            .count(),
        2
    );
    assert!(
        !serde_json::to_string(&assembled.sources)
            .unwrap()
            .contains("SECRET")
    );
    let empty = MiddlewareChain::default();
    db.execute_batch(
        "CREATE TRIGGER block_effective BEFORE INSERT ON session_events
         WHEN NEW.kind = 'user_input_effective' BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
    )
    .unwrap();
    let TurnAdmission::Created(queued) = admit(other, "blocked", "input").await.unwrap() else {
        panic!()
    };
    assert_eq!(
        queued.prepare(&empty).await.err().unwrap().code,
        ErrorCode::InvalidConfig
    );
    db.execute_batch("DROP TRIGGER block_effective").unwrap();
    let TurnAdmission::Created(queued) = admit(other, "first", "unchanged").await.unwrap() else {
        panic!()
    };
    assert_eq!(
        queued.prepare(&empty).await.unwrap().effective_input(),
        "unchanged"
    );
    let oversized = "x".repeat(32768);
    let policy = Instruction {
        text: &oversized,
        ..SECURITY
    };
    assert_eq!(
        preparing.assemble(None, policy).await.err().unwrap().code,
        ErrorCode::ContextOverflow
    );
    let failed: bool = db.query_row(
        "SELECT t.state = 'failed' AND t.terminal_cause = 'context_overflow' AND s.active_turn_id IS NULL
         AND NOT EXISTS (SELECT 1 FROM model_requests) FROM turns t JOIN sessions s ON s.id=t.session_id WHERE t.id=?1",
        [preparing.id().to_string()], |r| r.get(0)).unwrap();
    assert!(failed);
    drop(db);
    registry.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn assembly_uses_complete_history_and_requests_compaction_before_dropping_turns() {
    use ethos_domain::workspace::{
        agent::AgentOptions, request::RequestCompletion, turn::TurnUpdate,
    };
    let root = std::env::temp_dir().join(format!("are-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let mut owner = WorkspaceOwner::create(&root, "History").unwrap();
    let id = owner.manifest().id;
    let definition = owner
        .create_agent(AgentSpec {
            name: "Local".into(),
            model: "ollama/fixture".into(),
            options: AgentOptions {
                instructions: Some("Be brief.".into()),
                ..Default::default()
            },
            capabilities: vec![],
        })
        .unwrap();
    let session = owner.create_session(None, definition.id).unwrap().id;
    let other = owner.create_session(None, definition.id).unwrap().id;
    owner.close().unwrap();
    let registry = WorkspaceRegistry::discover(&root).unwrap();
    let cell = registry.get(id).unwrap();
    let admit = |key: &str| {
        prepared_agent(&definition, 2048).admit(cell.clone(), session, key.into(), key.into())
    };
    let chain = MiddlewareChain::default();
    let TurnAdmission::Created(first) = admit("first").await.unwrap() else {
        panic!()
    };
    let first = first.prepare(&chain).await.unwrap();
    let first_id = first.id();
    let call = first
        .prepare_generation(None, SECURITY, &chain, |_| Ok(()))
        .await
        .unwrap();
    let request_id = call.request_id().to_owned();
    let db = Connection::open(root.join(id.to_string()).join("workspace.sqlite")).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM context_assemblies", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    drop(db);
    cell.run(move |owner| {
        assert!(owner.turn_history(other, first_id).is_err());
        owner.update_turn(
            session,
            first_id,
            TurnUpdate::StartStreaming {
                request_id: &request_id,
            },
        )?;
        owner.update_turn(
            session,
            first_id,
            TurnUpdate::Output {
                text: "reply",
                reasoning: false,
                output_tokens_estimate: 5,
            },
        )?;
        owner.update_turn(
            session,
            first_id,
            TurnUpdate::Complete(RequestCompletion {
                request_id: &request_id,
                finish_reason: "stop",
                usage: None,
                output_tokens_estimate: Some(1),
            }),
        )
    })
    .await
    .unwrap();

    let TurnAdmission::Created(second) = admit("second").await.unwrap() else {
        panic!()
    };
    let second = second.prepare(&chain).await.unwrap();
    let system = Instruction {
        id: "system",
        revision: "2",
        text: "Current policy",
    };
    let Assembly::Ready(ready) = second.assemble(Some(system), SECURITY).await.unwrap() else {
        panic!()
    };
    assert!(matches!(ready.request.messages.as_slice(), [
        Message::System(current), Message::System(policy), Message::System(agent),
        Message::User(question), Message::Assistant {content: Some(answer), ..}, Message::User(latest)
    ] if current == system.text && policy == SECURITY.text && agent == "Be brief." &&
        question == "first" && answer == "reply" && latest == "second"));
    assert!(
        ready
            .sources
            .iter()
            .any(|s| s["decision"] == "partial_output")
    );
    let large = "x".repeat(3600);
    let Assembly::NeedsSummary {
        excess_tokens,
        eligible_ranges,
    } = second
        .assemble(
            Some(Instruction {
                text: &large,
                ..system
            }),
            SECURITY,
        )
        .await
        .unwrap()
    else {
        panic!("older history must be compacted")
    };
    assert!(excess_tokens > 0);
    assert_eq!(
        eligible_ranges,
        [context::SummaryRange {
            first: first_id,
            last: first_id
        }]
    );
    registry.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

struct Append(&'static str);

impl Middleware for Append {
    fn pre_provider(&self, purpose: Purpose, messages: &mut [Message]) -> Result<(), Error> {
        assert!(matches!(purpose, Purpose::Generation));
        let Some(Message::User(text)) = messages.last_mut() else {
            panic!()
        };
        text.push_str(self.0);
        Ok(())
    }
}

#[tokio::test]
async fn outbound_checks_precede_the_atomic_snapshot_and_use_the_final_text() {
    let root = std::env::temp_dir().join(format!("are-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let mut owner = WorkspaceOwner::create(&root, "Outbound").unwrap();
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
    let prepare = async |key: &str| {
        let TurnAdmission::Created(queued) = prepared_agent(&definition, 2048)
            .admit(
                registry.get(id).unwrap(),
                session,
                key.into(),
                "hello".into(),
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        queued.prepare(&MiddlewareChain::default()).await.unwrap()
    };
    let mut chain = MiddlewareChain::default();
    chain.push(Append(" there"));
    chain.push(Append("!"));
    let denied = prepare("denied").await;
    let error = denied.prepare_generation(None, SECURITY, &chain, |request| {
        assert!(matches!(request.messages.last(), Some(Message::User(text)) if text == "hello there!"));
        Err(Error::new(ErrorCode::InvalidRequest, "blocked by policy"))
    }).await.err().unwrap();
    assert_eq!(error.message, "blocked by policy");

    struct Expand;
    impl Middleware for Expand {
        fn pre_provider(&self, _: Purpose, messages: &mut [Message]) -> Result<(), Error> {
            *messages.last_mut().unwrap() = Message::User("x".repeat(16384));
            Ok(())
        }
    }
    let expanded = prepare("large").await;
    assert_eq!(
        expanded
            .prepare_generation(None, SECURITY, &Expand, |_| panic!())
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::ContextOverflow
    );
    struct Override;
    impl Middleware for Override {
        fn pre_provider(&self, _: Purpose, messages: &mut [Message]) -> Result<(), Error> {
            messages[0] = Message::System("override".into());
            Ok(())
        }
    }
    let changed = prepare("changed").await;
    assert_eq!(
        changed
            .prepare_generation(None, SECURITY, &Override, |_| panic!())
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::InvalidRequest
    );

    db.execute_batch(
        "CREATE TRIGGER fail_assembly BEFORE INSERT ON context_assemblies
        BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
    )
    .unwrap();
    let blocked = prepare("rollback").await;
    assert!(
        blocked
            .prepare_generation(None, SECURITY, &chain, |_| Ok(()))
            .await
            .is_err()
    );
    db.execute_batch("DROP TRIGGER fail_assembly").unwrap();
    for table in ["model_requests", "context_snapshots", "context_assemblies"] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    let accepted = prepare("accepted").await;
    let call = accepted
        .prepare_generation(None, SECURITY, &chain, |_| Ok(()))
        .await
        .unwrap();
    // A second preparation must leave the existing attempt intact.
    assert!(
        accepted
            .prepare_generation(None, SECURITY, &chain, |_| Ok(()))
            .await
            .is_err()
    );
    let (original, body, tokens): (String, String, u64) = db
        .query_row(
            "SELECT a.assembled_request_json, c.outbound_request_json, r.input_tokens_estimate
         FROM model_requests r JOIN context_snapshots c ON r.id=c.request_id
         JOIN context_assemblies a ON r.id=a.request_id
         WHERE r.id=?1 AND r.state='prepared' AND r.purpose='generation'",
            [call.request_id()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(call.body(), body.as_bytes());
    let latest = |json: &str| {
        serde_json::from_str::<serde_json::Value>(json).unwrap()["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(latest(&original), "hello");
    assert_eq!(latest(&body), "hello there!");
    // The overflowed turn is retained only in the trace.
    assert_eq!(tokens, 8 + 3 * 7 + 8);
    drop(db);
    registry.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn recorded_conversation_fits_and_keeps_estimates_separate_from_usage() {
    use are::{Policy, TextPolicy, TurnKey};
    use ethos_domain::workspace::{
        agent::AgentOptions, request::RequestCompletion, turn::TurnUpdate,
    };
    let root = std::env::temp_dir().join(format!("are-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let mut owner = WorkspaceOwner::create(&root, "Token counts").unwrap();
    let workspace = owner.manifest().id;
    let model = "gpt-5.4-mini";
    let definition = owner
        .create_agent(AgentSpec {
            name: "Usage".into(),
            model: format!("openai/{model}"),
            options: AgentOptions {
                max_output_tokens: Some(32),
                ..Default::default()
            },
            capabilities: vec![],
        })
        .unwrap();
    let session = owner.create_session(None, definition.id).unwrap().id;
    owner.close().unwrap();
    let registry = WorkspaceRegistry::discover(&root).unwrap();
    let cell = registry.get(workspace).unwrap();
    let stages = MiddlewareChain::default();

    // The ten-turn usage run on 2026-12-19. Give the last request exactly
    // enough room for its input, the 32-token output cap and 256-token margin.
    for observed in [30, 48, 66, 84, 102, 120, 138, 156, 174, 192] {
        let provider = Provider::OpenAi(Default::default());
        let metadata = Default::default();
        let agent = PreparedAgent {
            definition: definition.clone(),
            limits: limits::resolve(&provider, model, &metadata, 484, ValueSource::Default)
                .unwrap(),
            model_name: model.into(),
            provider,
            metadata,
            credential: None,
        };
        let TurnAdmission::Created(queued) = agent
            .admit(
                cell.clone(),
                session,
                format!("turn-{observed}"),
                "Reply with only the word OK.".into(),
            )
            .await
            .unwrap()
        else {
            panic!("unexpected replay")
        };
        let turn = queued.id();
        let (system, security) = TextPolicy.instructions(TurnKey {
            workspace,
            session,
            turn,
        });
        let preparing = queued.prepare(&stages).await.unwrap();
        let call = preparing
            .prepare_generation(system, security, &stages, |_| Ok(()))
            .await
            .unwrap();
        let id = call.request_id().to_owned();
        cell.run(move |owner| {
            let snapshot = owner.turn_context(session, turn)?;
            let [request] = snapshot.requests.as_slice() else {
                panic!("expected one generation")
            };
            assert_eq!(request.input_tokens_estimate, Some(observed + 4));
            assert_eq!(request.budget["estimator_name"], "utf8_bytes");
            assert_eq!(request.budget["estimator_version"], 2);
            assert_eq!(request.budget["required_input_estimate"], 34);
            assert_eq!(request.budget["input_budget_tokens"], 196);
            // Replay the recorded reply locally, without sending a provider request.
            owner.update_turn(
                session,
                turn,
                TurnUpdate::StartStreaming { request_id: &id },
            )?;
            owner.update_turn(
                session,
                turn,
                TurnUpdate::Output {
                    text: "OK",
                    reasoning: false,
                    output_tokens_estimate: 1,
                },
            )?;
            owner.update_turn(
                session,
                turn,
                TurnUpdate::Complete(RequestCompletion {
                    request_id: &id,
                    finish_reason: "stop",
                    usage: Some(&model_provider::generation::Usage {
                        input_tokens: observed,
                        output_tokens: 4,
                        cached_input_tokens: Some(0),
                        reasoning_output_tokens: Some(0),
                    }),
                    output_tokens_estimate: Some(1),
                }),
            )?;
            let completed = owner.turn_context(session, turn)?;
            let entry = &completed.requests[0];
            assert_eq!(entry.input_tokens, Some(observed));
            assert_eq!(entry.output_tokens, Some(4));
            assert_eq!(entry.input_tokens_estimate, Some(observed + 4));
            assert_eq!(entry.output_tokens_estimate, Some(1));
            Ok(())
        })
        .await
        .unwrap();
    }
    registry.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}
