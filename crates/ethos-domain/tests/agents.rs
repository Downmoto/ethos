use ethos_core::ErrorCode;
use ethos_domain::workspace::{
    WorkspaceId,
    agent::{AgentInput, AgentOptions, ModelReference},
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
        options: Default::default(),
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
        text.replace("options = {}", "options = { unknown = 1 }"),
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

#[test]
fn agent_options_round_trip_and_change_the_file_revision() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let original = owner.create_agent(input("Agent")).unwrap();
    assert_eq!(original.input.options, AgentOptions::default());
    let mut updated = original.input.clone();
    updated.options = toml::from_str(
        "instructions = 'Answer in Canadian English.'\ntemperature = 0.5\nmax_output_tokens = 2048",
    )
    .unwrap();
    let saved = owner
        .replace_agent(original.id, original.revision, updated.clone())
        .unwrap();
    assert_ne!(saved.revision, original.revision);
    assert_eq!(owner.agent(saved.id).unwrap().input, updated);
    let options = &saved.input.options;
    assert_eq!(
        options.instructions.as_deref(),
        Some("Answer in Canadian English.")
    );
    assert_eq!(options.temperature, Some(0.5));
    assert_eq!(options.max_output_tokens, Some(2048));
    owner.close().unwrap();
    let reopened = WorkspaceOwner::open(&root, original.workspace_id).unwrap();
    assert_eq!(reopened.agent(saved.id).unwrap(), saved);
    reopened.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rejects_invalid_options_without_replacing_the_agent() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let saved = owner.create_agent(input("Agent")).unwrap();
    for options in [
        AgentOptions {
            temperature: Some(-1.0),
            ..Default::default()
        },
        AgentOptions {
            temperature: Some(f64::NAN),
            ..Default::default()
        },
        AgentOptions {
            temperature: Some(f64::INFINITY),
            ..Default::default()
        },
        AgentOptions {
            max_output_tokens: Some(0),
            ..Default::default()
        },
    ] {
        let mut invalid = saved.input.clone();
        invalid.options = options;
        assert_eq!(
            owner
                .replace_agent(saved.id, saved.revision, invalid)
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(owner.agent(saved.id).unwrap(), saved);
    }
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn option_types_and_unknown_fields_are_rejected_on_deserialisation() {
    for text in [
        "instructions = 1",
        "temperature = 'hot'",
        "max_output_tokens = -1",
        "max_output_tokens = 1.5",
        "max_output_tokens = 4294967296",
        "unknown = true",
    ] {
        assert!(toml::from_str::<AgentOptions>(text).is_err(), "{text}");
    }
}

#[test]
fn model_references_resolve_exact_profile_ids() {
    let config: ethos_core::config::Config = toml::from_str("schema_version=1\n[[providers]]\nid='openai'\nkind='openai_chat'\nbase_url='https://api.openai.com/v1'\nauth='bearer'\nmetadata='none'\ntimeout_seconds=30\n[[providers]]\nid='local'\nkind='openai_chat'\nbase_url='http://127.0.0.1:11434/v1'\nauth='none'\nmetadata='ollama'\ntimeout_seconds=30\n").unwrap();
    let mut model = ModelReference {
        provider: "openai".into(),
        name: "same-model".into(),
    };
    assert_eq!(
        model.resolve_provider(&config).unwrap().base_url,
        "https://api.openai.com/v1"
    );
    model.provider = "local".into();
    assert_eq!(
        model.resolve_provider(&config).unwrap().base_url,
        "http://127.0.0.1:11434/v1"
    );
    model.provider = "Local".into();
    assert_eq!(
        model.resolve_provider(&config).unwrap_err().code,
        ErrorCode::InvalidRequest
    );
    model.provider = "local".into();
    model.name = " ".into();
    assert!(model.resolve_provider(&config).is_err());
}
