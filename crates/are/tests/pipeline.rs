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
    assert_eq!(
        assembled.input_tokens,
        (SECURITY.text.len() + "my [redacted]".len() + 16) as u64
    );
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
    let oversized = "x".repeat(8192);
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
        agent::AgentOptions,
        request::{Purpose, RequestCompletion, RequestSnapshot},
        turn::TurnUpdate,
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
    let Assembly::Ready(ready) = first.assemble(None, SECURITY).await.unwrap() else {
        panic!()
    };
    let generation = first
        .agent()
        .provider
        .prepare_generation(&ready.request)
        .unwrap();
    cell.run(move |owner| {
        assert!(owner.turn_history(other, first_id).is_err());
        let request_id = owner.prepare_request(
            session,
            first_id,
            RequestSnapshot {
                purpose: Purpose::Generation,
                generation: &generation,
                sources: &ready.sources,
                budget: &serde_json::to_value(&ready.budget).unwrap(),
                input_tokens_estimate: ready.input_tokens,
                metadata: &Default::default(),
            },
        )?;
        owner.update_turn(
            session,
            first_id,
            TurnUpdate::StartStreaming {
                request_id: &request_id,
            },
        )?;
        owner.update_turn(session, first_id, TurnUpdate::Delta("reply"))?;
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
    let large = "x".repeat(900);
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
