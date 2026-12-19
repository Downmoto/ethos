//! Workspace identity, independent of its current instance home.

pub mod agent;
pub mod database;
mod file_ops;
pub mod owner;
pub mod project;
pub mod registry;
pub mod request;
pub mod revision;
pub mod session;
pub mod turn;
pub mod usage;
pub mod worker;

use ethos_core::{Error, ErrorCode};
use revision::FileRevision;
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use uuid::Uuid;

/// Canonical, lowercase UUID used in workspace directories and references.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceId(Uuid);

impl WorkspaceId {
    /// Allocates a new portable workspace identity.
    pub fn generate() -> Self {
        Self(Uuid::new_v4())
    }
}

impl FromStr for WorkspaceId {
    type Err = InvalidWorkspaceId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let id = Uuid::parse_str(text).map_err(|_| InvalidWorkspaceId)?;
        if text != id.to_string() {
            return Err(InvalidWorkspaceId);
        }
        Ok(Self(id))
    }
}

impl std::fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A workspace ID was malformed or not in canonical form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidWorkspaceId;

impl std::fmt::Display for InvalidWorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("workspace ID must be a lowercase, hyphenated UUID")
    }
}

impl std::error::Error for InvalidWorkspaceId {}

/// Validated, portable metadata read from `workspace.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceManifest {
    pub id: WorkspaceId,
    pub name: String,
    pub revision: FileRevision,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawWorkspaceManifest {
    schema_version: u32,
    id: String,
    name: String,
}

impl WorkspaceManifest {
    /// Validates metadata for a workspace about to be created.
    pub fn new(id: WorkspaceId, name: &str) -> Result<Self, Error> {
        if name.trim().is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "workspace name must not be empty",
            ));
        }
        let revision = FileRevision::of(encode_manifest(id, name)?.as_bytes());
        Ok(Self {
            id,
            name: name.to_owned(),
            revision,
        })
    }

    /// Encodes the strict on-disk form.
    pub fn to_toml(&self) -> Result<String, Error> {
        encode_manifest(self.id, &self.name)
    }

    /// Reads a strict manifest and verifies its ID matches the directory name.
    pub fn parse(text: &str, directory_id: WorkspaceId) -> Result<Self, Error> {
        let raw: RawWorkspaceManifest = toml::from_str(text)
            .map_err(|error| Error::new(ErrorCode::InvalidConfig, error.to_string()))?;
        if raw.schema_version != 1 {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "workspace.toml schema_version must be 1",
            ));
        }
        let id = raw.id.parse().map_err(|_| {
            Error::new(ErrorCode::InvalidConfig, "workspace.toml has an invalid ID")
        })?;
        if id != directory_id {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "workspace.toml ID does not match its directory",
            ));
        }
        if raw.name.trim().is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "workspace.toml name must not be empty",
            ));
        }
        Ok(Self {
            id,
            name: raw.name,
            revision: FileRevision::of(text.as_bytes()),
        })
    }
}

fn encode_manifest(id: WorkspaceId, name: &str) -> Result<String, Error> {
    toml::to_string(&RawWorkspaceManifest {
        schema_version: 1,
        id: id.to_string(),
        name: name.to_owned(),
    })
    .map_err(|error| Error::new(ErrorCode::CriticalFailure, error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_canonical_workspace_ids() {
        let id = WorkspaceId::generate();
        let canonical = id.to_string();
        assert_eq!(canonical.parse::<WorkspaceId>().unwrap(), id);
        for invalid in [
            canonical.to_uppercase(),
            canonical.replace('-', ""),
            "../outside".to_owned(),
            "default".to_owned(),
        ] {
            assert!(invalid.parse::<WorkspaceId>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn manifest_requires_matching_id_and_strict_fields() {
        let id = WorkspaceId::generate();
        let text = format!("schema_version = 1\nid = \"{id}\"\nname = \"Research\"\n");
        assert_eq!(
            WorkspaceManifest::parse(&text, id).unwrap(),
            WorkspaceManifest {
                id,
                name: "Research".into(),
                revision: FileRevision::of(text.as_bytes()),
            }
        );
        for invalid in [
            text.replace("schema_version = 1", "schema_version = 2"),
            text.replace(&id.to_string(), &WorkspaceId::generate().to_string()),
            text.replace("name = \"Research\"", "name = \" \""),
            format!("{text}extra = true\n"),
            "schema_version = 1\nid = \"../outside\"\nname = \"Research\"\n".into(),
        ] {
            assert!(WorkspaceManifest::parse(&invalid, id).is_err(), "{invalid}");
        }
    }

    #[test]
    fn manifest_round_trips_escaped_name() {
        let id = WorkspaceId::generate();
        let manifest = WorkspaceManifest::new(id, "Owner's \"Research\"").unwrap();
        assert_eq!(
            WorkspaceManifest::parse(&manifest.to_toml().unwrap(), id).unwrap(),
            manifest
        );
        assert!(WorkspaceManifest::new(id, "   ").is_err());
    }
}
