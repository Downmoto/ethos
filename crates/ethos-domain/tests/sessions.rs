use ethos_core::{
    ErrorCode,
    config::{OpenAiProvider, Provider},
    metadata::ModelMetadataSnapshot,
    metadata_cache::CachedMetadata,
};
use ethos_domain::workspace::{
    WorkspaceId,
    agent::AgentSpec,
    owner::WorkspaceOwner,
    project::ProjectId,
    registry::WorkspaceRegistry,
    request::{Purpose, RequestCompletion, RequestSnapshot, SummaryDraft},
    session::SessionId,
    turn::{TurnAdmission, TurnId, TurnUpdate},
};
use model_provider::{
    generation::{Message, ModelRequest, Usage},
    provider::PreparedGeneration,
};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

fn root() -> PathBuf {
    let path = std::env::temp_dir().join(format!("ethos-sessions-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    path
}

fn agent_spec() -> AgentSpec {
    AgentSpec {
        name: "Agent".into(),
        model: "openai/model-1".into(),
        options: Default::default(),
        capabilities: Vec::new(),
    }
}

fn copy_directory(source: &Path, destination: &Path) {
    fs::create_dir(destination).unwrap();
    fs::set_permissions(destination, fs::metadata(source).unwrap().permissions()).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn sessions_keep_project_and_agent_ownership_after_restart() {
    let root = root();
    let mut first = WorkspaceOwner::create(&root, "First").unwrap();
    let mut second = WorkspaceOwner::create(&root, "Second").unwrap();
    let project = first.create_project("Visible").unwrap();
    let other_project = second.create_project("Other").unwrap();
    let agent = first.create_agent(agent_spec()).unwrap();
    let other_agent = second.create_agent(agent_spec()).unwrap();
    assert!(
        first
            .create_session(Some(other_project.id), agent.id)
            .is_err()
    );
    assert!(
        first
            .create_session(Some(project.id), other_agent.id)
            .is_err()
    );
    let default_session = first.create_session(None, agent.id).unwrap();
    let visible_session = first.create_session(Some(project.id), agent.id).unwrap();
    assert_eq!(default_session.project_id, ProjectId::Default);
    assert_eq!(visible_session.project_id, project.id);
    assert_eq!(visible_session.workspace_id, first.manifest().id);
    assert_eq!(visible_session.revision, 0);
    assert!(visible_session.created_at.ends_with('Z'));
    assert_eq!(first.sessions(None).unwrap().len(), 2);
    assert_eq!(
        first.sessions(Some(ProjectId::Default)).unwrap().as_slice(),
        std::slice::from_ref(&default_session)
    );
    assert_eq!(
        first.sessions(Some(project.id)).unwrap().as_slice(),
        std::slice::from_ref(&visible_session)
    );
    assert_eq!(second.sessions(None).unwrap().len(), 0);
    let id = first.manifest().id;
    first.close().unwrap();
    second.close().unwrap();
    let reopened = WorkspaceOwner::open(&root, id).unwrap();
    assert_eq!(
        reopened.session(default_session.id).unwrap(),
        default_session
    );
    assert_eq!(
        reopened.session(visible_session.id).unwrap(),
        visible_session
    );
    assert_eq!(
        reopened.session(SessionId::generate()).unwrap_err().code,
        ErrorCode::NotFound
    );
    reopened.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn history_append_advances_revision_in_one_transaction() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let agent = owner.create_agent(agent_spec()).unwrap();
    let session = owner.create_session(None, agent.id).unwrap();
    let first = owner
        .append_session_event(session.id, 0, "test", "{}")
        .unwrap();
    assert_eq!(first.revision, 1);
    assert_eq!(
        owner
            .append_session_event(session.id, 0, "test", "{}")
            .unwrap_err()
            .code,
        ErrorCode::StaleRevision
    );
    assert_eq!(
        owner
            .append_session_event(session.id, 1, "test", "{ broken")
            .unwrap_err()
            .code,
        ErrorCode::InvalidRequest
    );
    assert_eq!(owner.session(session.id).unwrap(), first);
    let second = owner
        .append_session_event(session.id, 1, "test", "{}")
        .unwrap();
    assert_eq!(second.revision, 2);
    let db_path = root
        .join(owner.manifest().id.to_string())
        .join("workspace.sqlite");
    owner.close().unwrap();
    let connection = rusqlite::Connection::open(db_path).unwrap();
    let sequences = connection
        .prepare("SELECT sequence FROM session_events ORDER BY sequence")
        .unwrap()
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(sequences, [1, 2]);
    drop(connection);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn clean_workspace_copy_preserves_session_and_history() {
    let source = root();
    let destination = root();
    let mut owner = WorkspaceOwner::create(&source, "Portable").unwrap();
    let workspace_id = owner.manifest().id;
    let project = owner.create_project("Project").unwrap();
    let agent = owner.create_agent(agent_spec()).unwrap();
    let session = owner.create_session(Some(project.id), agent.id).unwrap();
    let updated = owner
        .append_session_event(session.id, 0, "test", "{\"saved\":true}")
        .unwrap();
    owner.close().unwrap();

    copy_directory(
        &source.join(workspace_id.to_string()),
        &destination.join(workspace_id.to_string()),
    );
    let copied = WorkspaceOwner::open(&destination, workspace_id).unwrap();
    assert_eq!(copied.project(project.id).unwrap(), project);
    assert_eq!(copied.agent(agent.id).unwrap(), agent);
    assert_eq!(copied.session(session.id).unwrap(), updated);
    copied.close().unwrap();
    let db = rusqlite::Connection::open(
        destination
            .join(workspace_id.to_string())
            .join("workspace.sqlite"),
    )
    .unwrap();
    let payload: String = db
        .query_row(
            "SELECT payload_json FROM session_events WHERE session_id = ?1 AND sequence = 1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(payload, "{\"saved\":true}");
    drop(db);
    fs::remove_dir_all(source).unwrap();
    fs::remove_dir_all(destination).unwrap();
}

#[test]
fn version_one_workspaces_are_isolated_and_keep_their_history() {
    let root = root();
    let old = WorkspaceOwner::create(&root, "Legacy").unwrap();
    let old_id = old.manifest().id;
    old.close().unwrap();
    let healthy = WorkspaceOwner::create(&root, "Current").unwrap();
    let healthy_id = healthy.manifest().id;
    healthy.close().unwrap();

    let path = root.join(old_id.to_string()).join("workspace.sqlite");
    let file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    drop(file);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA user_version = 1;
         CREATE TABLE session_events (session_id TEXT, sequence INTEGER, kind TEXT, payload_json TEXT, created_at TEXT);
         INSERT INTO session_events VALUES ('legacy', 1, 'test', '{}', '2026-01-01T00:00:00Z');",
    ).unwrap();
    drop(db);
    let original = fs::read(&path).unwrap();

    let registry = WorkspaceRegistry::discover(&root).unwrap();
    assert_eq!(registry.ids().collect::<Vec<_>>(), [healthy_id]);
    assert_eq!(registry.issues().len(), 1);
    assert_eq!(registry.issues()[0].resource_id, Some(old_id));
    assert_eq!(registry.issues()[0].code, ErrorCode::InvalidConfig);
    assert_eq!(fs::read(&path).unwrap(), original);
    registry.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn turn_admission_snapshots_agent_and_input_and_serialises_the_session() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let workspace = owner.manifest().id;
    let mut spec = agent_spec();
    spec.options.instructions = Some("Original instructions".into());
    let agent = owner.create_agent(spec).unwrap();
    let session = owner.create_session(None, agent.id).unwrap();
    let other_session = owner.create_session(None, agent.id).unwrap();
    let different_agent = owner.create_agent(agent_spec()).unwrap();
    let provider = Provider::OpenAi(OpenAiProvider::default());

    assert_eq!(
        owner
            .admit_turn(session.id, "first", "input", &different_agent, &provider)
            .unwrap_err()
            .code,
        ErrorCode::InvalidRequest
    );
    let TurnAdmission::Created(turn) = owner
        .admit_turn(session.id, "first", "first input é", &agent, &provider)
        .unwrap()
    else {
        panic!("first submission was replayed");
    };
    let mut changed = agent.spec.clone();
    changed.options.instructions = Some("New instructions".into());
    let edited = owner
        .replace_agent(agent.id, agent.revision, changed)
        .unwrap();
    assert_eq!(
        owner
            .admit_turn(session.id, "first", "first input é", &edited, &provider)
            .unwrap(),
        TurnAdmission::Replay(turn)
    );
    assert_eq!(
        owner
            .admit_turn(session.id, "first", "different body", &edited, &provider)
            .unwrap_err()
            .code,
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        owner
            .admit_turn(session.id, "second", "first input é", &edited, &provider)
            .unwrap_err()
            .code,
        ErrorCode::SessionBusy
    );
    assert!(matches!(
        owner
            .admit_turn(
                other_session.id,
                "first",
                "second session",
                &edited,
                &provider
            )
            .unwrap(),
        TurnAdmission::Created(_)
    ));
    assert_eq!(owner.session(session.id).unwrap().revision, 1);
    owner.close().unwrap();

    let mut reopened = WorkspaceOwner::open(&root, workspace).unwrap();
    assert_eq!(
        reopened
            .admit_turn(session.id, "first", "first input é", &edited, &provider)
            .unwrap(),
        TurnAdmission::Replay(turn)
    );
    reopened.close().unwrap();
    let connection =
        rusqlite::Connection::open(root.join(workspace.to_string()).join("workspace.sqlite"))
            .unwrap();
    let stored = connection.query_row(
        "SELECT s.active_turn_id, t.state, t.agent_definition_json, t.agent_revision, e.payload_json
         FROM sessions s JOIN turns t ON t.id = s.active_turn_id
         JOIN session_events e ON e.turn_id = t.id WHERE s.id = ?1",
        [session.id.to_string()],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?, row.get::<_, String>(4)?)),
    ).unwrap();
    assert_eq!(stored.0, turn.to_string());
    assert_eq!(stored.1, "queued");
    assert_eq!(
        serde_json::from_str::<AgentSpec>(&stored.2).unwrap(),
        agent.spec
    );
    assert_eq!(stored.3, agent.revision.to_string());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stored.4).unwrap(),
        serde_json::json!({"text": "first input é"})
    );
    drop(connection);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn event_write_failure_rolls_back_turn_and_active_pointer() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let agent = owner.create_agent(agent_spec()).unwrap();
    let session = owner.create_session(None, agent.id).unwrap();
    let db = rusqlite::Connection::open(
        root.join(owner.manifest().id.to_string())
            .join("workspace.sqlite"),
    )
    .unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_input BEFORE INSERT ON session_events
         BEGIN SELECT RAISE(ABORT, 'injected event write failure'); END;",
    )
    .unwrap();
    let provider = Provider::OpenAi(OpenAiProvider::default());
    assert!(
        owner
            .admit_turn(session.id, "first", "input", &agent, &provider)
            .is_err()
    );
    assert_eq!(owner.session(session.id).unwrap().revision, 0);
    let count: i64 = db
        .query_row("SELECT count(*) FROM turns", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
    db.execute_batch("DROP TRIGGER reject_input").unwrap();
    assert!(matches!(
        owner
            .admit_turn(session.id, "first", "input", &agent, &provider)
            .unwrap(),
        TurnAdmission::Created(_)
    ));
    drop(db);
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

fn admit(owner: &mut WorkspaceOwner) -> (SessionId, TurnId) {
    let agent = owner.create_agent(agent_spec()).unwrap();
    let session = owner.create_session(None, agent.id).unwrap().id;
    let provider = Provider::OpenAi(OpenAiProvider::default());
    let TurnAdmission::Created(turn) = owner
        .admit_turn(session, "key", "hello", &agent, &provider)
        .unwrap()
    else {
        panic!("new session replayed an existing turn");
    };
    (session, turn)
}

fn generation(provider: &Provider) -> PreparedGeneration {
    provider
        .prepare_generation(&ModelRequest {
            model: "model-1".into(),
            messages: vec![Message::User("hello 🦀".into())],
            temperature: None,
            max_output_tokens: None,
            tools: vec![],
        })
        .unwrap()
}

fn prepare_request(owner: &mut WorkspaceOwner, session: SessionId, turn: TurnId) -> String {
    owner
        .prepare_request(
            session,
            turn,
            RequestSnapshot {
                assembly: None,
                generation: &generation(&Provider::OpenAi(Default::default())),
                purpose: Purpose::Generation,
                metadata: &Default::default(),
                input_tokens_estimate: 8,
                sources: &[],
                budget: &json!({"limit":4096}),
            },
        )
        .unwrap()
}

fn delta(text: &str, output_tokens_estimate: u64) -> TurnUpdate<'_> {
    TurnUpdate::Output {
        text,
        reasoning: false,
        output_tokens_estimate,
    }
}

fn stream(owner: &mut WorkspaceOwner) -> (SessionId, TurnId, String) {
    let (session, turn) = admit(owner);
    owner
        .update_turn(session, turn, TurnUpdate::Prepare("hello"))
        .unwrap();
    let id = prepare_request(owner, session, turn);
    owner
        .update_turn(
            session,
            turn,
            TurnUpdate::StartStreaming { request_id: &id },
        )
        .unwrap();
    owner.update_turn(session, turn, delta("first", 5)).unwrap();
    (session, turn, id)
}

fn record(db: &rusqlite::Connection, turn: TurnId) -> serde_json::Value {
    let json: String = db.query_row(
        "SELECT json_object('turn', t.state, 'cause', t.terminal_cause, 'active', s.active_turn_id,
            'request', r.state, 'estimate', r.output_tokens_estimate, 'actual', r.output_tokens, 'revision', s.revision, 'events',
            (SELECT json_group_array(json_object('kind', kind, 'body', json(payload_json)) ORDER BY sequence)
             FROM session_events WHERE turn_id = t.id))
         FROM turns t JOIN sessions s ON s.id = t.session_id
         LEFT JOIN model_requests r ON r.turn_id = t.id WHERE t.id = ?1",
        [turn.to_string()], |row| row.get(0),
    ).unwrap();
    serde_json::from_str(&json).unwrap()
}

#[test]
fn completion_commits_ordered_output_usage_and_terminal_event_together() {
    use TurnUpdate::*;
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Completion").unwrap();
    let db = rusqlite::Connection::open(
        root.join(owner.manifest().id.to_string())
            .join("workspace.sqlite"),
    )
    .unwrap();
    let (session, turn, request_id) = stream(&mut owner);
    let usage = model_provider::generation::Usage {
        input_tokens: 11,
        output_tokens: 7,
        cached_input_tokens: Some(5),
        reasoning_output_tokens: Some(3),
    };
    let finish = || {
        Complete(RequestCompletion {
            request_id: &request_id,
            finish_reason: "length",
            usage: Some(&usage),
            output_tokens_estimate: Some(6),
        })
    };
    owner.update_turn(session, turn, delta(" 🦀", 10)).unwrap();
    let before = record(&db, turn);
    assert_eq!(before["events"][1]["body"]["text"], "hello");
    assert_eq!(before["events"][1]["kind"], "user_input_effective");
    assert!(
        owner
            .update_turn(session, turn, delta(&"x".repeat(65537), 65547))
            .is_err()
    );
    assert!(
        owner
            .update_turn(
                session,
                turn,
                Complete(RequestCompletion {
                    request_id: "wrong",
                    finish_reason: "stop",
                    usage: None,
                    output_tokens_estimate: None
                })
            )
            .is_err()
    );
    db.execute_batch(
        "CREATE TRIGGER reject_terminal BEFORE INSERT ON session_events
        WHEN NEW.kind = 'turn_state' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .unwrap();
    assert!(owner.update_turn(session, turn, finish()).is_err());
    assert_eq!(record(&db, turn), before);
    db.execute_batch("DROP TRIGGER reject_terminal").unwrap();
    owner.update_turn(session, turn, finish()).unwrap();
    let after = record(&db, turn);
    assert_eq!(after["turn"], "completed");
    assert_eq!(after["request"], "completed");
    assert!(after["active"].is_null());
    assert_eq!(after["revision"], 8);
    assert_eq!(
        after["events"][6],
        serde_json::json!({"kind":"assistant_final","body":{"text":"first 🦀","finish_reason":"length","truncated":true}})
    );
    assert_eq!(after["events"][7]["body"]["state"], "completed");
    let accounted: bool = db.query_row("SELECT input_tokens=11 AND output_tokens=7 AND cached_input_tokens=5
        AND reasoning_output_tokens=3 AND finish_reason='length' AND ended_at IS NOT NULL FROM model_requests", [], |row| row.get(0)).unwrap();
    assert!(accounted);
    let context = owner.turn_context(session, turn).unwrap();
    let [request] = context.requests.as_slice() else {
        panic!("expected one generation")
    };
    assert_eq!(request.request_id, request_id);
    assert_eq!(request.input_tokens_estimate, Some(8));
    assert_eq!(request.output_tokens_estimate, Some(6));
    assert_eq!(request.input_tokens, Some(11));
    assert_eq!(request.output_tokens, Some(7));
    assert_eq!(request.cached_input_tokens, Some(5));
    assert_eq!(request.reasoning_output_tokens, Some(3));
    assert_eq!(request.budget["limit"], 4096);
    assert!(
        !serde_json::to_string(&context)
            .unwrap()
            .contains("hello 🦀")
    );
    assert!(owner.update_turn(session, turn, Cancel).is_err());
    owner.recover_turns().unwrap();
    assert_eq!(record(&db, turn), after);
    drop(db);
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn invalid_transitions_and_stopped_streams_never_publish_a_final_message() {
    use TurnUpdate::*;
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Stopped").unwrap();
    let db = rusqlite::Connection::open(
        root.join(owner.manifest().id.to_string())
            .join("workspace.sqlite"),
    )
    .unwrap();
    let (session, turn) = admit(&mut owner);
    assert!(owner.update_turn(session, turn, delta("early", 5)).is_err());
    assert!(
        owner
            .update_turn(
                session,
                turn,
                StartStreaming {
                    request_id: "missing"
                }
            )
            .is_err()
    );
    owner.update_turn(session, turn, Prepare("hello")).unwrap();
    assert!(owner.update_turn(session, turn, Prepare("hello")).is_err());
    assert!(
        owner
            .update_turn(
                session,
                turn,
                StartStreaming {
                    request_id: "missing"
                }
            )
            .is_err()
    );
    for (update, expected, request, cause) in [
        (Cancel, "cancelled", "unknown", "cancelled"),
        (Interrupt, "interrupted", "unknown", "interrupted"),
        (
            Fail {
                code: "malformed_stream",
            },
            "failed",
            "failed",
            "malformed_stream",
        ),
    ] {
        let (other, active, _) = stream(&mut owner);
        assert!(owner.update_turn(session, active, Cancel).is_err());
        // A private checkpoint can revise the estimate without a visible delta.
        owner.update_turn(other, active, delta("", 4)).unwrap();
        owner.update_turn(other, active, update).unwrap();
        assert!(owner.update_turn(other, active, delta("late", 9)).is_err());
        let result = record(&db, active);
        assert_eq!(result["turn"], expected);
        assert_eq!(result["cause"], cause);
        assert_eq!(result["request"], request);
        assert_eq!(result["estimate"], 4);
        assert!(result["actual"].is_null());
        assert!(result["active"].is_null());
        let events = result["events"].as_array().unwrap();
        assert_eq!(events[4]["body"]["text"], "first");
        if expected == "failed" {
            assert_eq!(
                events[5],
                serde_json::json!({"kind":"failure","body":{"code":cause}})
            );
        }
        assert_eq!(events.last().unwrap()["body"]["state"], expected);
        assert!(events.iter().all(|e| e["kind"] != "assistant_final"));
    }
    owner.update_turn(session, turn, Cancel).unwrap();
    drop(db);
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn restart_reconciles_each_active_state_once_and_preserves_partial_output() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Recovery").unwrap();
    let id = owner.manifest().id;
    let path = root.join(id.to_string()).join("workspace.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    let (session, queued) = admit(&mut owner);
    let (other, preparing) = admit(&mut owner);
    owner
        .update_turn(other, preparing, TurnUpdate::Prepare("hello"))
        .unwrap();
    prepare_request(&mut owner, other, preparing);
    let (_, streaming, _) = stream(&mut owner);
    drop(db);
    owner.close().unwrap();
    let mut owner = WorkspaceOwner::open(&root, id).unwrap();
    owner.recover_turns().unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    for turn in [queued, preparing, streaming] {
        let result = record(&db, turn);
        assert_eq!(result["turn"], "interrupted");
        assert_eq!(result["cause"], "restart");
        assert!(result["active"].is_null());
        if turn != queued {
            assert_eq!(result["request"], "unknown");
        }
        assert_eq!(
            result["events"].as_array().unwrap().last().unwrap()["body"]["state"],
            "interrupted"
        );
        owner.recover_turns().unwrap();
        assert_eq!(record(&db, turn), result);
    }
    assert_eq!(record(&db, streaming)["estimate"], 5);
    assert!(record(&db, streaming)["actual"].is_null());
    assert_eq!(record(&db, streaming)["events"][4]["body"]["text"], "first");
    let agent = owner
        .agent(owner.session(session).unwrap().agent_id)
        .unwrap();
    assert!(matches!(
        owner
            .admit_turn(
                session,
                "next",
                "input",
                &agent,
                &Provider::OpenAi(OpenAiProvider::default())
            )
            .unwrap(),
        TurnAdmission::Created(_)
    ));
    drop(db);
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

fn catalogue(price: f64) -> ModelMetadataSnapshot {
    catalogue_with_cost(json!({"text":{
            "input":{"price":price,"cache":{"read":1},"overrides":[{"when":{"context":{"gt":10}},"price":4,"cache":{"read":2}}]},
            "output":{"price":10,"reasoning":20}
    }}))
}

fn catalogue_with_cost(cost: serde_json::Value) -> ModelMetadataSnapshot {
    let document = json!({"openai":{"id":"openai","models":{"model-1":{
        "id":"model-1","type":"chat","api":{"chat-completions":{}},
        "cost":cost
    }}}});
    ModelMetadataSnapshot {
        catalogue: Some(
            CachedMetadata::new(serde_json::to_vec(&document).unwrap(), None, 100)
                .unwrap()
                .into(),
        ),
        ..Default::default()
    }
}

fn finished_turn(
    owner: &mut WorkspaceOwner,
    session: SessionId,
    turn: TurnId,
    provider: &Provider,
) -> TurnId {
    let request = owner
        .prepare_request(
            session,
            turn,
            RequestSnapshot {
                assembly: None,
                purpose: Purpose::Generation,
                generation: &generation(provider),
                sources: &[],
                budget: &json!({}),
                input_tokens_estimate: 8,
                metadata: &Default::default(),
            },
        )
        .unwrap();
    owner
        .update_turn(
            session,
            turn,
            TurnUpdate::StartStreaming {
                request_id: &request,
            },
        )
        .unwrap();
    owner
        .update_turn(session, turn, delta("a complete answer", 17))
        .unwrap();
    owner
        .update_turn(session, turn, TurnUpdate::Complete(completion(&request)))
        .unwrap();
    let agent = owner
        .agent(owner.session(session).unwrap().agent_id)
        .unwrap();
    let TurnAdmission::Created(next) = owner
        .admit_turn(session, &request, "next", &agent, provider)
        .unwrap()
    else {
        unreachable!()
    };
    owner
        .update_turn(session, next, TurnUpdate::Prepare("next"))
        .unwrap();
    next
}

fn completion(request_id: &str) -> RequestCompletion<'_> {
    RequestCompletion {
        request_id,
        finish_reason: "stop",
        usage: None,
        output_tokens_estimate: None,
    }
}

fn draft(first: TurnId) -> SummaryDraft {
    SummaryDraft {
        first,
        last: first,
        text: "gist".into(),
        prompt_revision: "v1".into(),
        source_ids: vec!["question".into(), "answer".into()],
        parents: vec![],
        before_tokens: 30,
        after_tokens: 12,
    }
}

#[test]
fn ledger_commits_exact_snapshots_and_prices_each_attempt_from_its_own_revision() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Ledger").unwrap();
    let db = rusqlite::Connection::open(
        root.join(owner.manifest().id.to_string())
            .join("workspace.sqlite"),
    )
    .unwrap();
    let (session, turn) = admit(&mut owner);
    owner
        .update_turn(session, turn, TurnUpdate::Prepare("hello"))
        .unwrap();
    let previous = turn;
    let turn = finished_turn(
        &mut owner,
        session,
        previous,
        &Provider::OpenAi(Default::default()),
    );
    let generation = generation(&Provider::OpenAi(Default::default()));
    let sources = [json!({"sequence":2}), json!({"sequence":1})];
    let budget = json!({"limit":4096,"source":"fallback"});
    let prepare = |owner: &mut WorkspaceOwner, purpose, metadata: &ModelMetadataSnapshot| {
        owner.prepare_request(
            session,
            turn,
            RequestSnapshot {
                assembly: None,
                generation: &generation,
                purpose,
                metadata,
                input_tokens_estimate: 8,
                sources: &sources,
                budget: &budget,
            },
        )
    };
    let mut metadata = catalogue(2.0);
    db.execute_batch(
        "CREATE TRIGGER reject_snapshot BEFORE INSERT ON context_snapshots
        BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .unwrap();
    assert!(prepare(&mut owner, Purpose::Summary, &metadata).is_err());
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM model_requests WHERE purpose='summary'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER reject_snapshot").unwrap();
    let attempt = prepare(&mut owner, Purpose::Summary, &metadata).unwrap();
    assert!(prepare(&mut owner, Purpose::Summary, &metadata).is_err());
    owner
        .fail_attempt(session, turn, &attempt, "unavailable")
        .unwrap();
    let summary = prepare(&mut owner, Purpose::Summary, &metadata).unwrap();
    assert_ne!(attempt, summary);
    let stored: (String,String,String,String) = db.query_row(
        "SELECT r.state,c.outbound_request_json,c.sources_json,c.budget_json FROM model_requests r
         JOIN context_snapshots c ON c.request_id=r.id WHERE r.id=?1
         AND r.provider_id='openai' AND r.api_surface='chat-completions'", [&summary],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(stored.0, "prepared");
    assert_eq!(stored.1.as_bytes(), generation.body());
    assert_eq!(stored.2, json!(sources).to_string());
    assert_eq!(stored.3, budget.to_string());
    let qualifiers: String = db
        .query_row(
            "SELECT pricing_qualifiers_json FROM model_requests WHERE id=?1",
            [&summary],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&qualifiers).unwrap(),
        json!({"service_tier":"default","region":"global","batch":false})
    );
    let old_revision = metadata.catalogue.as_ref().unwrap().revision().to_string();
    metadata = catalogue(3.0);
    let result = RequestCompletion {
        request_id: &summary,
        finish_reason: "stop",
        usage: None,
        output_tokens_estimate: Some(3),
    };
    owner
        .complete_summary(session, turn, result, &draft(previous))
        .unwrap();
    assert!(
        owner
            .complete_summary(session, turn, result, &draft(previous))
            .is_err()
    );
    let id = prepare(&mut owner, Purpose::Generation, &metadata).unwrap();
    owner
        .update_turn(
            session,
            turn,
            TurnUpdate::StartStreaming { request_id: &id },
        )
        .unwrap();
    let usage = Usage {
        input_tokens: 12,
        output_tokens: 5,
        cached_input_tokens: Some(2),
        reasoning_output_tokens: Some(1),
    };
    owner
        .update_turn(
            session,
            turn,
            TurnUpdate::Complete(RequestCompletion {
                request_id: &id,
                usage: Some(&usage),
                ..result
            }),
        )
        .unwrap();
    let cost = |id: &str| -> (String, f64, String, f64, Option<u64>, u64) {
        db.query_row("SELECT cost_basis,estimated_cost_usd,metadata_revision,json_extract(price_json,'$.text.input.price'),
            input_tokens,output_tokens_estimate FROM model_requests WHERE id=?1", [id],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).unwrap()
    };
    assert_eq!(
        cost(&summary),
        ("estimated_usage".into(), 46e-6, old_revision, 2.0, None, 3)
    );
    assert_eq!(
        cost(&id),
        (
            "provider_usage".into(),
            104e-6,
            metadata.catalogue.unwrap().revision().into(),
            3.0,
            Some(12),
            3
        )
    );
    drop(db);
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn local_ollama_keeps_unpriced_usage_and_rejects_another_connection() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Ollama").unwrap();
    let agent = owner
        .create_agent(AgentSpec {
            model: "ollama/model-1".into(),
            ..agent_spec()
        })
        .unwrap();
    let session = owner.create_session(None, agent.id).unwrap().id;
    let provider = Provider::Ollama(Default::default());
    let TurnAdmission::Created(turn) = owner
        .admit_turn(session, "key", "hello", &agent, &provider)
        .unwrap()
    else {
        unreachable!()
    };
    owner
        .update_turn(session, turn, TurnUpdate::Prepare("hello"))
        .unwrap();
    let previous = turn;
    let turn = finished_turn(&mut owner, session, previous, &provider);
    let mut prepare = |provider: &Provider| {
        owner.prepare_request(
            session,
            turn,
            RequestSnapshot {
                assembly: None,
                purpose: Purpose::Summary,
                generation: &generation(provider),
                sources: &[],
                budget: &json!({}),
                input_tokens_estimate: 12,
                metadata: &catalogue(99.0),
            },
        )
    };
    assert!(prepare(&Provider::OpenAi(Default::default())).is_err());
    let id = prepare(&provider).unwrap();
    let usage = Usage {
        input_tokens: 10,
        output_tokens: 3,
        cached_input_tokens: None,
        reasoning_output_tokens: None,
    };
    owner
        .complete_summary(
            session,
            turn,
            RequestCompletion {
                request_id: &id,
                finish_reason: "stop",
                usage: Some(&usage),
                output_tokens_estimate: None,
            },
            &draft(previous),
        )
        .unwrap();
    let db = rusqlite::Connection::open(
        root.join(owner.manifest().id.to_string())
            .join("workspace.sqlite"),
    )
    .unwrap();
    assert!(db.query_row("SELECT input_tokens=10 AND output_tokens=3 AND input_tokens_estimate=12 AND price_json IS NULL
        AND estimated_cost_usd IS NULL AND cost_basis='unknown'
        AND provider_id='ollama' AND api_surface='ollama-chat'
        AND json_type(pricing_qualifiers_json,'$.region')='null'
        FROM model_requests WHERE purpose='summary'",[],|r| r.get::<_,bool>(0)).unwrap());
    drop(db);
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn summary_replacement_is_atomic_and_keeps_history_and_lineage_after_restart() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Summaries").unwrap();
    let id = owner.manifest().id;
    let db =
        rusqlite::Connection::open(root.join(id.to_string()).join("workspace.sqlite")).unwrap();
    let provider = Provider::OpenAi(Default::default());
    let (session, first) = admit(&mut owner);
    owner
        .update_turn(session, first, TurnUpdate::Prepare("hello"))
        .unwrap();
    let second = finished_turn(&mut owner, session, first, &provider);
    let active = finished_turn(&mut owner, session, second, &provider);
    let original = record(&db, first)["events"].clone();
    let prepare = |owner: &mut WorkspaceOwner| {
        owner
            .prepare_request(
                session,
                active,
                RequestSnapshot {
                    assembly: None,
                    purpose: Purpose::Summary,
                    generation: &generation(&provider),
                    metadata: &Default::default(),
                    sources: &[],
                    budget: &json!({}),
                    input_tokens_estimate: 45,
                },
            )
            .unwrap()
    };
    let parent = prepare(&mut owner);
    owner
        .complete_summary(session, active, completion(&parent), &draft(first))
        .unwrap();
    let child = prepare(&mut owner);
    let mut merged = draft(first);
    merged.last = second;
    assert!(
        owner
            .complete_summary(session, active, completion(&child), &merged)
            .is_err()
    );
    merged.parents.push(parent.clone());
    merged.source_ids[0] = parent.clone();
    merged.last = active;
    assert!(
        owner
            .complete_summary(session, active, completion(&child), &merged)
            .is_err()
    );
    merged.last = second;
    assert!(
        owner
            .complete_summary(
                session,
                active,
                RequestCompletion {
                    finish_reason: "length",
                    ..completion(&child)
                },
                &merged
            )
            .is_err()
    );
    db.execute_batch(
        "CREATE TRIGGER fail_summary BEFORE INSERT ON session_events
        WHEN NEW.kind='summary_created' BEGIN SELECT RAISE(ABORT,'injected'); END;",
    )
    .unwrap();
    assert!(
        owner
            .complete_summary(session, active, completion(&child), &merged)
            .is_err()
    );
    let prior = owner.summaries(session).unwrap();
    assert_eq!(prior.len(), 1);
    assert!(prior[0].superseded_by.is_none());
    let state: String = db
        .query_row(
            "SELECT state FROM model_requests WHERE id=?1",
            [&child],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "prepared");
    db.execute_batch("DROP TRIGGER fail_summary").unwrap();
    owner
        .complete_summary(session, active, completion(&child), &merged)
        .unwrap();
    let pending = prepare(&mut owner);
    owner.close().unwrap();
    let mut owner = WorkspaceOwner::open(&root, id).unwrap();
    owner.recover_turns().unwrap();
    assert!(
        owner
            .turn_context(session, first)
            .unwrap()
            .summaries
            .is_empty()
    );
    let context = owner.turn_context(session, active).unwrap();
    assert_eq!(context.requests.len(), 3);
    assert_eq!(context.requests[2].state, "unknown");
    assert_eq!(context.summaries.len(), 2);
    assert_eq!(context.summaries[0].request_id, parent);
    assert_eq!(context.summaries[1].request_id, child);
    assert_eq!(context.summaries[1].parents, json!([parent]));

    // A later request references only the replacement. Its ancestors must still
    // be visible without including summary text or unrelated requests.
    let agent = owner
        .agent(owner.session(session).unwrap().agent_id)
        .unwrap();
    let TurnAdmission::Created(next) = owner
        .admit_turn(session, "later", "later", &agent, &provider)
        .unwrap()
    else {
        unreachable!()
    };
    owner
        .update_turn(session, next, TurnUpdate::Prepare("later"))
        .unwrap();
    owner
        .prepare_request(
            session,
            next,
            RequestSnapshot {
                assembly: None,
                purpose: Purpose::Generation,
                generation: &generation(&provider),
                metadata: &Default::default(),
                sources: &[json!({"kind":"summary","id":child})],
                budget: &json!({}),
                input_tokens_estimate: 20,
            },
        )
        .unwrap();
    let later = owner.turn_context(session, next).unwrap();
    assert_eq!(later.requests.len(), 1);
    assert_eq!(later.summaries.len(), 2);
    assert_eq!(later.summaries[0].request_id, parent);
    assert_eq!(later.summaries[1].request_id, child);
    owner
        .update_turn(session, next, TurnUpdate::Cancel)
        .unwrap();
    let stored = owner.summaries(session).unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].superseded_by.as_ref(), Some(&child));
    assert_eq!(stored[1].draft.parents, [parent]);
    assert_eq!(stored[1].model, "model-1");
    assert!(stored[1].last_sequence > stored[0].last_sequence);
    assert_eq!(record(&db, first)["events"], original);
    assert_eq!(
        db.query_row(
            "SELECT state FROM model_requests WHERE id=?1",
            [pending],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "unknown"
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM session_events WHERE kind='summary_created'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    drop(db);
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn summary_attempt_limit_includes_failed_attempts() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Quota").unwrap();
    let (session, turn) = admit(&mut owner);
    owner
        .update_turn(session, turn, TurnUpdate::Prepare("hello"))
        .unwrap();
    for i in 0..=8 {
        let request = owner.prepare_request(
            session,
            turn,
            RequestSnapshot {
                assembly: None,
                purpose: Purpose::Summary,
                generation: &generation(&Provider::OpenAi(Default::default())),
                metadata: &Default::default(),
                sources: &[],
                budget: &json!({}),
                input_tokens_estimate: 45,
            },
        );
        if i == 8 {
            assert_eq!(request.unwrap_err().code, ErrorCode::ContextOverflow);
        } else {
            owner
                .fail_attempt(session, turn, &request.unwrap(), "unavailable")
                .unwrap();
        }
    }
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn opening_a_slice_four_workspace_adds_summary_storage_and_preserves_events() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Existing").unwrap();
    let id = owner.manifest().id;
    let (session, turn) = admit(&mut owner);
    owner.close().unwrap();
    let path = root.join(id.to_string()).join("workspace.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    let before = record(&db, turn);
    db.execute_batch("DROP TABLE context_summaries").unwrap();
    drop(db);
    let owner = WorkspaceOwner::open(&root, id).unwrap();
    assert!(owner.summaries(session).unwrap().is_empty());
    owner.close().unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(record(&db, turn), before);
    drop(db);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn only_followers_of_the_committed_turn_wake_and_terminal_replay_needs_no_watch() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Followers").unwrap();
    let (a, first) = admit(&mut owner);
    let (b, second) = admit(&mut owner);
    assert!(owner.subscribe_turn(b, first, None).is_err());
    let follow = |owner: &mut WorkspaceOwner, session, turn| {
        owner
            .subscribe_turn(session, turn, None)
            .unwrap()
            .1
            .unwrap()
    };
    let mut first_watch = follow(&mut owner, a, first);
    let mut peer = follow(&mut owner, a, first);
    let mut other = follow(&mut owner, b, second);
    assert!(owner.update_turn(a, first, delta("early", 5)).is_err());
    assert!(!first_watch.has_changed().unwrap());
    owner
        .update_turn(a, first, TurnUpdate::Prepare("hello"))
        .unwrap();
    assert!(first_watch.has_changed().unwrap());
    assert!(peer.has_changed().unwrap());
    first_watch.borrow_and_update();
    peer.borrow_and_update();
    assert!(!other.has_changed().unwrap());
    owner.update_turn(a, first, TurnUpdate::Cancel).unwrap();
    first_watch.changed().await.unwrap();
    peer.changed().await.unwrap();
    assert!(first_watch.changed().await.is_err());
    assert!(!other.has_changed().unwrap());
    let (page, watch) = owner.subscribe_turn(a, first, None).unwrap();
    assert!(page.terminal && watch.is_none());
    owner.recover_turns().unwrap();
    other.changed().await.unwrap();
    assert!(other.changed().await.is_err());
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn history_reads_only_unsummarised_text_and_preserves_decoded_lengths_after_reopen() {
    use ethos_domain::workspace::turn::{HistoryContent, HistoryKind};
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "History").unwrap();
    let id = owner.manifest().id;
    let (session, first) = admit(&mut owner);
    let input = "🦫\n\"".repeat(1024);
    owner
        .update_turn(session, first, TurnUpdate::Prepare(&input))
        .unwrap();
    let provider = Provider::OpenAi(Default::default());
    let active = finished_turn(&mut owner, session, first, &provider);
    let before = owner.turn_history(session, active).unwrap();
    assert!(matches!(&before[1].content,HistoryContent::Effective(s) if s==&input));
    assert!(matches!(&before[3].content,HistoryContent::Final(s) if s=="a complete answer"));
    let request = owner
        .prepare_request(
            session,
            active,
            RequestSnapshot {
                assembly: None,
                generation: &generation(&provider),
                purpose: Purpose::Summary,
                metadata: &Default::default(),
                input_tokens_estimate: 8000,
                sources: &[],
                budget: &json!({}),
            },
        )
        .unwrap();
    owner
        .complete_summary(session, active, completion(&request), &draft(first))
        .unwrap();
    owner.close().unwrap();
    // Simulate a version 2 workspace created before the projection index.
    let db =
        rusqlite::Connection::open(root.join(id.to_string()).join("workspace.sqlite")).unwrap();
    db.execute_batch("DROP INDEX session_history").unwrap();
    drop(db);
    let owner = WorkspaceOwner::open(&root, id).unwrap();
    let after = owner.turn_history(session, active).unwrap();
    assert_eq!(before.len(), after.len());
    let expected = [
        (HistoryKind::Original, 5),
        (HistoryKind::Effective, input.len() as u64),
        (HistoryKind::Delta, 17),
        (HistoryKind::Final, 17),
        (HistoryKind::Original, 4),
    ];
    for (event, (kind, n)) in after.iter().zip(expected) {
        assert!(matches!(event.content,HistoryContent::Omitted(k, bytes) if k==kind && bytes==n));
    }
    assert!(matches!(&after[5].content, HistoryContent::Effective(s) if s=="next"));
    assert_eq!(
        owner.turn_events(session, first, None).unwrap().events[1].payload["text"],
        input
    );
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn global_openai_usage_excludes_the_regional_processing_surcharge() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Pricing").unwrap();
    let (session, turn) = admit(&mut owner);
    owner
        .update_turn(session, turn, TurnUpdate::Prepare("hello"))
        .unwrap();
    // GPT-5.4 mini rates and qualifiers from Models.dev revision 9ea74a9c.
    let metadata = catalogue_with_cost(json!({
        "text":{"input":{"price":0.75,"cache":{"read":0.075}},"output":{"price":4.5}},
        "web_search":{"price":10},
        "multipliers":[
            {"when":{"service_tier":{"equals":"priority"}},"factor":{"text":2}},
            {"when":{"service_tier":{"equals":"flex"}},"factor":{"text":0.5}},
            {"when":{"not":{"region":{"equals":"global"}}},"factor":{"text":1.1}},
            {"when":{"batch":{"equals":true}},"factor":{"text":0.5}}
        ]
    }));
    let id = owner
        .prepare_request(
            session,
            turn,
            RequestSnapshot {
                purpose: Purpose::Generation,
                assembly: None,
                generation: &generation(&Provider::OpenAi(Default::default())),
                metadata: &metadata,
                input_tokens_estimate: 111,
                sources: &[],
                budget: &json!({}),
            },
        )
        .unwrap();
    owner
        .update_turn(
            session,
            turn,
            TurnUpdate::StartStreaming { request_id: &id },
        )
        .unwrap();
    owner.update_turn(session, turn, delta("OK", 2)).unwrap();
    owner
        .update_turn(
            session,
            turn,
            TurnUpdate::Complete(RequestCompletion {
                usage: Some(&Usage {
                    input_tokens: 30,
                    output_tokens: 4,
                    cached_input_tokens: Some(0),
                    reasoning_output_tokens: Some(0),
                }),
                output_tokens_estimate: Some(2),
                ..completion(&id)
            }),
        )
        .unwrap();
    let rows = owner.usage_requests(&Default::default(), None, 1).unwrap();
    assert_eq!(rows[0].cost_basis, "provider_usage");
    assert_eq!(rows[0].estimated_cost_usd, Some(0.0000405));
    let totals = owner.usage_totals(&Default::default()).unwrap();
    assert_eq!(totals.missing_cost_requests, 0);
    assert_eq!(totals.estimated_cost_usd, Some(0.0000405));
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn opening_earlier_v2_requests_preserves_usage_and_cost_without_inventing_qualifiers() {
    let root = root();
    let owner = WorkspaceOwner::create(&root, "Earlier pricing").unwrap();
    let workspace = owner.manifest().id;
    owner.close().unwrap();
    let path = root.join(workspace.to_string()).join("workspace.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "ALTER TABLE model_requests DROP COLUMN pricing_qualifiers_json;
        INSERT INTO model_requests (id,project_id,purpose,provider_id,model_name,api_surface,state,
            started_at,input_tokens,output_tokens,price_json,estimated_cost_usd,cost_basis)
        VALUES ('legacy','default','generation','openai','model-1','chat-completions','completed',
            '2026-12-19T01:13:27.308Z',30,4,'{}',0.0000405,'provider_usage')",
    )
    .unwrap();
    drop(db);
    let mut owner = WorkspaceOwner::open(&root, workspace).unwrap();
    let totals = owner.usage_totals(&Default::default()).unwrap();
    assert_eq!(totals.estimated_cost_usd, Some(0.0000405));
    let (session, turn) = admit(&mut owner);
    owner
        .update_turn(session, turn, TurnUpdate::Prepare("hello"))
        .unwrap();
    let new = prepare_request(&mut owner, session, turn);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert!(
        db.query_row(
            "SELECT pricing_qualifiers_json IS NULL AND price_json='{}'
        AND input_tokens=30 AND output_tokens=4 AND cost_basis='provider_usage'
        FROM model_requests WHERE id='legacy'",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
    assert!(
        db.query_row(
            "SELECT pricing_qualifiers_json IS NOT NULL FROM model_requests WHERE id=?1",
            [new],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
    drop(db);
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}
