use are::{
    PreparedAgent, limits,
    pipeline::{Middleware, MiddlewareChain},
};
use ethos_core::{Error, ErrorCode, config::ValueSource};
use ethos_domain::workspace::{
    WorkspaceId, agent::AgentSpec, owner::WorkspaceOwner, registry::WorkspaceRegistry,
    turn::TurnAdmission,
};
use model_provider::provider::Provider;
use rusqlite::Connection;
use std::{fs, os::unix::fs::DirBuilderExt};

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
        let provider = Provider::Ollama(Default::default());
        let metadata = Default::default();
        let agent = PreparedAgent {
            definition: definition.clone(),
            limits: limits::resolve(&provider, "fixture", &metadata, 8192, ValueSource::Default)
                .unwrap(),
            model_name: "fixture".into(),
            credential: None,
            provider,
            metadata,
        };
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
    drop(db);
    registry.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}
