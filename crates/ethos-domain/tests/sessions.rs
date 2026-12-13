use ethos_core::{
    ErrorCode,
    config::{OpenAiProvider, Provider},
};
use ethos_domain::workspace::{
    WorkspaceId, agent::AgentSpec, owner::WorkspaceOwner, project::ProjectId,
    registry::WorkspaceRegistry, session::SessionId, turn::TurnAdmission,
};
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
