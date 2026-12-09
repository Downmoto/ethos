use ethos_core::ErrorCode;
use ethos_domain::workspace::{
    WorkspaceId,
    agent::{AgentInput, ModelReference},
    owner::WorkspaceOwner,
    project::ProjectId,
    session::SessionId,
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

fn agent_input() -> AgentInput {
    AgentInput {
        name: "Agent".into(),
        model: ModelReference {
            provider: "example".into(),
            name: "model-1".into(),
        },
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
    let agent = first.create_agent(agent_input()).unwrap();
    let other_agent = second.create_agent(agent_input()).unwrap();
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
    let agent = owner.create_agent(agent_input()).unwrap();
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
    let agent = owner.create_agent(agent_input()).unwrap();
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
