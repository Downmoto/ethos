//! Strict, workspace-owned saved agent definitions.

use super::{
    WorkspaceId,
    file_ops::{rename_no_replace, sync_directory, write_private},
    revision::{self, FileRevision},
};
use ethos_core::{Error, ErrorCode, home::validate_private_path};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path, str::FromStr};
use uuid::Uuid;

/// Canonical UUID used for a saved agent definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentId(Uuid);

impl FromStr for AgentId {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let id = Uuid::parse_str(text)
            .map_err(|_| Error::new(ErrorCode::InvalidRequest, "invalid agent ID"))?;
        if id.to_string() != text {
            return Err(Error::new(ErrorCode::InvalidRequest, "invalid agent ID"));
        }
        Ok(Self(id))
    }
}

impl std::fmt::Display for AgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Writable fields of a saved agent.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    pub name: String,
    pub model: String,
    pub options: AgentOptions,
    pub capabilities: Vec<String>,
}

/// Text generation options. Omitted sampling values retain provider defaults;
/// the ARE selects a capped output reserve when max_output_tokens is omitted.
/// Model-specific support and bounds are checked before turn admission.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

impl AgentOptions {
    pub fn validate(&self) -> Result<(), Error> {
        if self
            .temperature
            .is_some_and(|value| !value.is_finite() || value < 0.0)
        {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "temperature must be finite and nonnegative",
            ));
        }
        if self.max_output_tokens == Some(0) {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "max_output_tokens must be positive",
            ));
        }
        Ok(())
    }
}

/// Validated agent definition and revision of its exact TOML bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentDefinition {
    pub workspace_id: WorkspaceId,
    pub id: AgentId,
    pub spec: AgentSpec,
    pub revision: FileRevision,
    legacy_provider: Option<String>,
}

/// An agent file that could not be read, with an ID when its name is valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentIssue {
    pub id: Option<AgentId>,
    pub code: ErrorCode,
}

/// Valid definitions and isolated file errors from one agents directory.
#[derive(Debug)]
pub struct AgentListing {
    pub items: Vec<AgentDefinition>,
    pub issues: Vec<AgentIssue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAgentDefinition {
    schema_version: u32,
    id: String,
    name: String,
    model: StoredModel,
    options: AgentOptions,
    capabilities: Vec<String>,
}

/// Compatibility is confined to reading saved files; public writes use strings.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum StoredModel {
    Name(String),
    Legacy { provider: String, name: String },
}

impl AgentDefinition {
    /// Resolve the original provider ID for a legacy file before interpreting its display string.
    pub fn selected_model(&self) -> Result<(ethos_core::config::ProviderId, &str), Error> {
        if let Some(provider) = &self.legacy_provider {
            provider
                .parse::<ethos_core::config::ProviderId>()
                .map_err(|error| Error::new(ErrorCode::InvalidRequest, error.message))?;
        }
        self.spec.selected_model()
    }

    fn parse(bytes: &[u8], workspace_id: WorkspaceId, expected_id: AgentId) -> Result<Self, Error> {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| Error::new(ErrorCode::InvalidConfig, "agent file is not UTF-8"))?;
        let raw: RawAgentDefinition = toml::from_str(text)
            .map_err(|error| Error::new(ErrorCode::InvalidConfig, error.to_string()))?;
        let id: AgentId = raw
            .id
            .parse()
            .map_err(|_| Error::new(ErrorCode::InvalidConfig, "agent file has an invalid ID"))?;
        let (model, legacy_provider) = match raw.model {
            StoredModel::Name(model) => (model, None),
            StoredModel::Legacy { provider, name } => {
                if provider.trim().is_empty() || name.trim().is_empty() {
                    return Err(Error::new(
                        ErrorCode::InvalidConfig,
                        "invalid legacy agent model",
                    ));
                }
                (format!("{provider}/{name}"), Some(provider))
            }
        };
        let spec = AgentSpec {
            name: raw.name,
            model,
            options: raw.options,
            capabilities: raw.capabilities,
        };
        let validation = if legacy_provider.is_some() {
            spec.validate_fields()
        } else {
            spec.validate()
        };
        if raw.schema_version != 1 || id != expected_id || validation.is_err() {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "invalid agent definition",
            ));
        }
        Ok(Self {
            workspace_id,
            id,
            spec,
            revision: FileRevision::of(bytes),
            legacy_provider,
        })
    }

    pub(super) fn read(
        agents_directory: &Path,
        workspace_id: WorkspaceId,
        id: AgentId,
    ) -> Result<Self, Error> {
        validate_private_path(agents_directory, false)?;
        let agent_path = agents_directory.join(format!("{id}.toml"));
        if fs::symlink_metadata(&agent_path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(Error::new(ErrorCode::NotFound, "agent was not found"));
        }
        let bytes = revision::read_definition_file(&agent_path)?;
        Self::parse(&bytes, workspace_id, id)
    }

    pub(super) fn create(
        agents_directory: &Path,
        workspace_id: WorkspaceId,
        spec: AgentSpec,
    ) -> Result<Self, Error> {
        validate_private_path(agents_directory, false)?;
        spec.validate()?;
        let id = AgentId(Uuid::new_v4());
        let bytes = encode(id, &spec);
        let temporary_path = agents_directory.join(format!(".creating-{id}.toml"));
        write_private(&temporary_path, &bytes)?;
        rename_no_replace(
            &temporary_path,
            &agents_directory.join(format!("{id}.toml")),
        )?;
        sync_directory(agents_directory)?;
        Ok(Self {
            workspace_id,
            id,
            spec,
            revision: FileRevision::of(&bytes),
            legacy_provider: None,
        })
    }

    pub(super) fn replace(
        agents_directory: &Path,
        workspace_id: WorkspaceId,
        id: AgentId,
        expected_revision: FileRevision,
        spec: AgentSpec,
    ) -> Result<Self, Error> {
        spec.validate()?;
        Self::read(agents_directory, workspace_id, id)?;
        let bytes = encode(id, &spec);
        let agent_path = agents_directory.join(format!("{id}.toml"));
        let revision = revision::replace_definition_file(&agent_path, expected_revision, &bytes)?;
        Ok(Self {
            workspace_id,
            id,
            spec,
            revision,
            legacy_provider: None,
        })
    }

    pub(super) fn list(
        agents_directory: &Path,
        workspace_id: WorkspaceId,
    ) -> Result<AgentListing, Error> {
        validate_private_path(agents_directory, false)?;
        let mut listing = AgentListing {
            items: Vec::new(),
            issues: Vec::new(),
        };
        for entry in fs::read_dir(agents_directory).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                listing.issues.push(AgentIssue {
                    id: None,
                    code: ErrorCode::InvalidConfig,
                });
                continue;
            };
            if name.starts_with(".creating-") || name.starts_with(".replacing-") {
                continue;
            }
            let id = name
                .strip_suffix(".toml")
                .and_then(|name| name.parse::<AgentId>().ok());
            match id {
                Some(id) => match Self::read(agents_directory, workspace_id, id) {
                    Ok(agent) => listing.items.push(agent),
                    Err(error) => listing.issues.push(AgentIssue {
                        id: Some(id),
                        code: error.code,
                    }),
                },
                None => listing.issues.push(AgentIssue {
                    id: None,
                    code: ErrorCode::InvalidConfig,
                }),
            }
        }
        listing.items.sort_by_key(|agent| agent.id);
        listing.issues.sort_by_key(|issue| issue.id);
        Ok(listing)
    }
}

impl AgentSpec {
    /// Selects a built-in provider while preserving its complete opaque model name.
    pub fn selected_model(&self) -> Result<(ethos_core::config::ProviderId, &str), Error> {
        ethos_core::config::selected_model(&self.model)
            .map_err(|error| Error::new(ErrorCode::InvalidRequest, error.message))
    }

    pub fn validate(&self) -> Result<(), Error> {
        self.validate_fields()?;
        self.selected_model()?;
        Ok(())
    }

    fn validate_fields(&self) -> Result<(), Error> {
        if self.name.trim().is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "agent name must not be empty",
            ));
        }
        self.options.validate()?;
        if !self.capabilities.is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "agent capabilities must be empty in 0.3.0",
            ));
        }
        Ok(())
    }
}

fn encode(id: AgentId, spec: &AgentSpec) -> Vec<u8> {
    let quoted = |value: &str| toml::Value::String(value.to_owned()).to_string();
    format!(
        "schema_version = 1\nid = {}\nname = {}\nmodel = {}\noptions = {}\ncapabilities = []\n",
        quoted(&id.to_string()),
        quoted(&spec.name),
        quoted(&spec.model),
        toml::Value::try_from(&spec.options).expect("validated agent options serialise to TOML"),
    )
    .into_bytes()
}

fn io_error(error: std::io::Error) -> Error {
    Error::new(
        ErrorCode::InvalidConfig,
        format!("agent definition: {error}"),
    )
}
