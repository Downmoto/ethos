use ethos_core::ErrorCode;
use ethos_domain::workspace::{
    WorkspaceId,
    agent::{AgentInput, ModelReference},
    owner::WorkspaceOwner,
};
use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf};

fn root() -> PathBuf {
    let path = std::env::temp_dir().join(format!("ethos-agents-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    path
}

fn input(name: &str) -> AgentInput {
    AgentInput {
        name: name.to_owned(),
        model: ModelReference {
            provider: "example".into(),
            name: "model-1".into(),
        },
        options: toml::Table::new(),
        capabilities: Vec::new(),
    }
}

#[test]
fn agents_round_trip_and_stale_replacements_are_rejected() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let agent = owner.create_agent(input("Owner's \"Agent\"")).unwrap();
    let other = WorkspaceOwner::create(&root, "Other").unwrap();
    assert_eq!(agent.workspace_id, owner.manifest().id);
    assert!(other.agent(agent.id).is_err());
    assert_eq!(owner.agent(agent.id).unwrap(), agent);
    assert_eq!(
        owner.agents().unwrap().items.as_slice(),
        std::slice::from_ref(&agent)
    );
    let updated = owner
        .replace_agent(agent.id, agent.revision, input("Updated"))
        .unwrap();
    assert_eq!(updated.id, agent.id);
    assert_ne!(updated.revision, agent.revision);
    assert_eq!(
        owner
            .replace_agent(agent.id, agent.revision, input("Stale"))
            .unwrap_err()
            .code,
        ErrorCode::StaleRevision
    );
    owner.close().unwrap();
    other.close().unwrap();
    let reopened = WorkspaceOwner::open(&root, agent.workspace_id).unwrap();
    assert_eq!(reopened.agent(agent.id).unwrap(), updated);
    reopened.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn invalid_agent_is_isolated_from_valid_agent() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let valid = owner.create_agent(input("Valid")).unwrap();
    let invalid = owner.create_agent(input("Invalid")).unwrap();
    let path = root
        .join(owner.manifest().id.to_string())
        .join("agents")
        .join(format!("{}.toml", invalid.id));
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        text.replace("options = {}", "options = { temperature = 1 }"),
    )
    .unwrap();
    let listing = owner.agents().unwrap();
    assert_eq!(listing.items, [valid]);
    assert_eq!(listing.issues.len(), 1);
    assert_eq!(listing.issues[0].id, Some(invalid.id));
    assert_eq!(listing.issues[0].code, ErrorCode::InvalidConfig);
    assert!(owner.agent(invalid.id).is_err());
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rejects_unsupported_fields_and_direct_edits() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let mut unsupported = input("Agent");
    unsupported.capabilities.push("future".into());
    assert!(owner.create_agent(unsupported).is_err());
    let mut unsupported = input("Agent");
    unsupported
        .options
        .insert("temperature".into(), toml::Value::Integer(1));
    assert!(owner.create_agent(unsupported).is_err());
    let agent = owner.create_agent(input("Agent")).unwrap();
    let path = root
        .join(owner.manifest().id.to_string())
        .join("agents")
        .join(format!("{}.toml", agent.id));
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace("name = \"Agent\"", "name = \"Human\"")).unwrap();
    assert_eq!(
        owner
            .replace_agent(agent.id, agent.revision, input("Overwrite"))
            .unwrap_err()
            .code,
        ErrorCode::StaleRevision
    );
    let edited = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{edited}extra = true\n")).unwrap();
    assert_eq!(
        owner.agent(agent.id).unwrap_err().code,
        ErrorCode::InvalidConfig
    );
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}
