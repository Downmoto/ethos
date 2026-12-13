use ethos_core::ErrorCode;
use ethos_domain::workspace::{
    WorkspaceId,
    agent::{AgentOptions, AgentSpec},
    owner::WorkspaceOwner,
};
use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf};

fn root() -> PathBuf {
    let path = std::env::temp_dir().join(format!("ethos-agents-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    path
}

fn spec(name: &str) -> AgentSpec {
    AgentSpec {
        name: name.to_owned(),
        model: "openai/model-1".into(),
        options: Default::default(),
        capabilities: Vec::new(),
    }
}

#[test]
fn agents_round_trip_and_stale_replacements_are_rejected() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let agent = owner.create_agent(spec("Owner's \"Agent\"")).unwrap();
    let other = WorkspaceOwner::create(&root, "Other").unwrap();
    assert_eq!(agent.workspace_id, owner.manifest().id);
    assert!(other.agent(agent.id).is_err());
    assert_eq!(owner.agent(agent.id).unwrap(), agent);
    assert_eq!(
        owner.agents().unwrap().items.as_slice(),
        std::slice::from_ref(&agent)
    );
    let updated = owner
        .replace_agent(agent.id, agent.revision, spec("Updated"))
        .unwrap();
    assert_eq!(updated.id, agent.id);
    assert_ne!(updated.revision, agent.revision);
    assert_eq!(
        owner
            .replace_agent(agent.id, agent.revision, spec("Stale"))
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
    let valid = owner.create_agent(spec("Valid")).unwrap();
    let invalid = owner.create_agent(spec("Invalid")).unwrap();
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
    let mut unsupported = spec("Agent");
    unsupported.capabilities.push("future".into());
    assert!(owner.create_agent(unsupported).is_err());
    let agent = owner.create_agent(spec("Agent")).unwrap();
    let path = root
        .join(owner.manifest().id.to_string())
        .join("agents")
        .join(format!("{}.toml", agent.id));
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace("name = \"Agent\"", "name = \"Human\"")).unwrap();
    assert_eq!(
        owner
            .replace_agent(agent.id, agent.revision, spec("Overwrite"))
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
    let original = owner.create_agent(spec("Agent")).unwrap();
    assert_eq!(original.spec.options, AgentOptions::default());
    let mut updated = original.spec.clone();
    updated.options = toml::from_str(
        "instructions = 'Answer in Canadian English.'\ntemperature = 0.5\nmax_output_tokens = 2048",
    )
    .unwrap();
    let saved = owner
        .replace_agent(original.id, original.revision, updated.clone())
        .unwrap();
    assert_ne!(saved.revision, original.revision);
    assert_eq!(owner.agent(saved.id).unwrap().spec, updated);
    let options = &saved.spec.options;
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
    let saved = owner.create_agent(spec("Agent")).unwrap();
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
        let mut invalid = saved.spec.clone();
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
fn model_strings_select_built_ins_and_preserve_opaque_names() {
    use ethos_core::config::ProviderId;
    let mut agent = spec("Assistant");
    for (model, id, name) in [
        (
            "openai/namespace/not-in-metadata:tag",
            ProviderId::OpenAi,
            "namespace/not-in-metadata:tag",
        ),
        (
            "ollama/library/model:latest",
            ProviderId::Ollama,
            "library/model:latest",
        ),
    ] {
        agent.model = model.into();
        agent.validate().unwrap();
        assert_eq!(agent.selected_model().unwrap(), (id, name));
    }
    for invalid in [
        "",
        "openai",
        "/model",
        "openai/",
        "openai/ \n",
        "OpenAI/model",
        "unknown/model",
    ] {
        agent.model = invalid.into();
        assert_eq!(
            agent.validate().unwrap_err().code,
            ErrorCode::InvalidRequest,
            "{invalid}"
        );
    }
}

#[test]
fn legacy_model_reads_preserve_bytes_and_revisions_until_explicit_replacement() {
    use ethos_domain::workspace::revision::FileRevision;
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let agent = owner.create_agent(spec("Assistant")).unwrap();
    let path = root
        .join(owner.manifest().id.to_string())
        .join("agents")
        .join(format!("{}.toml", agent.id));
    let canonical = fs::read_to_string(&path).unwrap();
    assert!(canonical.contains("model = \"openai/model-1\""));
    let legacy = canonical.replace(
        "model = \"openai/model-1\"",
        "model = { provider = 'openai', name = 'namespace/model:tag' }",
    );
    fs::write(&path, &legacy).unwrap();
    let read = owner.agent(agent.id).unwrap();
    assert_eq!(read.spec.model, "openai/namespace/model:tag");
    assert_eq!(read.revision, FileRevision::of(legacy.as_bytes()));
    assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
    let updated = owner
        .replace_agent(agent.id, read.revision, read.spec)
        .unwrap();
    assert_eq!(updated.id, agent.id);
    assert_ne!(updated.revision, read.revision);
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("model = \"openai/namespace/model:tag\"")
    );
    let malformed = legacy.replace(
        "name = 'namespace/model:tag'",
        "name = 'namespace/model:tag', extra = true",
    );
    fs::write(&path, malformed).unwrap();
    assert_eq!(
        owner.agent(agent.id).unwrap_err().code,
        ErrorCode::InvalidConfig
    );
    let legacy_custom = canonical.replace(
        "model = \"openai/model-1\"",
        "model = { provider = 'openai/old-custom-profile', name = 'model' }",
    );
    fs::write(&path, &legacy_custom).unwrap();
    let custom = owner.agent(agent.id).unwrap();
    assert_eq!(custom.spec.model, "openai/old-custom-profile/model");
    assert!(custom.spec.selected_model().is_ok());
    assert!(custom.selected_model().is_err());
    assert_eq!(custom.revision, FileRevision::of(legacy_custom.as_bytes()));
    assert_eq!(fs::read_to_string(&path).unwrap(), legacy_custom);
    let mut replacement = custom.spec;
    replacement.model = "ollama/model".into();
    assert!(
        owner
            .replace_agent(agent.id, custom.revision, replacement)
            .is_ok()
    );
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}
