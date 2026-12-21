//! Project identity and file-backed definitions within one workspace.

use super::{
    WorkspaceId,
    file_ops::{create_directory, rename_no_replace, sync_directory, write_private},
    owner::WorkspaceOwner,
    revision::{self, FileRevision},
};
use ethos_core::{Error, ErrorCode, home::validate_private_path};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path, str::FromStr};
use uuid::Uuid;

const MANIFEST: &str = "project.toml";
const FILES: &str = "files";

/// A project ID, including the reserved hidden project for unscoped sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProjectId {
    Default,
    Visible(Uuid),
}

impl FromStr for ProjectId {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "default" {
            return Ok(Self::Default);
        }
        super::canonical_uuid(text)
            .map(Self::Visible)
            .ok_or_else(|| Error::invalid_request("invalid project ID"))
    }
}

impl std::fmt::Display for ProjectId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Default => f.write_str("default"),
            Self::Visible(id) => id.fmt(f),
        }
    }
}

/// Validated project metadata with its owning workspace ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectManifest {
    pub workspace_id: WorkspaceId,
    pub id: ProjectId,
    pub name: String,
    pub revision: FileRevision,
}

/// A project entry that could not be exposed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectIssue {
    Invalid {
        id: Option<ProjectId>,
        code: ErrorCode,
    },
    InterruptedCreation {
        id: Option<ProjectId>,
    },
}

/// Valid visible projects and issues in one workspace.
#[derive(Debug)]
pub struct ProjectListing {
    pub items: Vec<ProjectManifest>,
    pub issues: Vec<ProjectIssue>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawProjectManifest {
    schema_version: u32,
    id: String,
    name: String,
}

impl ProjectManifest {
    fn parse(text: &str, workspace_id: WorkspaceId, expected_id: ProjectId) -> Result<Self, Error> {
        let raw: RawProjectManifest =
            toml::from_str(text).map_err(|error| Error::invalid_config(error.to_string()))?;
        let id: ProjectId = raw
            .id
            .parse()
            .map_err(|_| Error::invalid_config("project.toml has an invalid ID"))?;
        if raw.schema_version != 1
            || id != expected_id
            || raw.name.trim().is_empty()
            || (id == ProjectId::Default && raw.name != "Default")
        {
            return Err(Error::invalid_config("invalid project.toml"));
        }
        Ok(Self {
            workspace_id,
            id,
            name: raw.name,
            revision: FileRevision::of(text.as_bytes()),
        })
    }

    /// Reads an existing project without following a symlink or creating files.
    pub(super) fn read(
        project_directory: &Path,
        id: ProjectId,
        workspace_id: WorkspaceId,
    ) -> Result<Self, Error> {
        if fs::symlink_metadata(project_directory)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(Error::not_found("project was not found"));
        }
        validate_private_path(project_directory, false)?;
        let manifest_path = project_directory.join(MANIFEST);
        validate_private_path(&manifest_path, true)?;
        validate_private_path(&project_directory.join(FILES), false)?;
        let manifest_bytes = revision::read_definition_file(&manifest_path)?;
        let manifest_toml = String::from_utf8(manifest_bytes)
            .map_err(|_| Error::invalid_config("project.toml is not UTF-8"))?;
        Self::parse(&manifest_toml, workspace_id, id)
    }
}

impl WorkspaceOwner {
    /// Reads a project by its validated ID, including the hidden default.
    pub fn project(&self, id: ProjectId) -> Result<ProjectManifest, Error> {
        ProjectManifest::read(
            &self.projects_path().join(id.to_string()),
            id,
            self.manifest().id,
        )
    }

    /// Creates a visible project inside this workspace.
    pub fn create_project(&mut self, name: &str) -> Result<ProjectManifest, Error> {
        let projects_directory = &self.projects_path();
        validate_private_path(projects_directory, false)?;
        if name.trim().is_empty() {
            return Err(Error::invalid_request("project name must not be empty"));
        }
        let id = ProjectId::Visible(Uuid::new_v4());
        let temporary_directory = projects_directory.join(format!(".creating-{id}"));
        create_directory(&temporary_directory)?;
        let manifest_toml = encode(id, name)?;
        let project = ProjectManifest {
            workspace_id: self.manifest().id,
            id,
            name: name.to_owned(),
            revision: FileRevision::of(manifest_toml.as_bytes()),
        };
        write_private(
            &temporary_directory.join(MANIFEST),
            manifest_toml.as_bytes(),
        )?;
        create_directory(&temporary_directory.join(FILES))?;
        sync_directory(&temporary_directory.join(FILES))?;
        sync_directory(&temporary_directory)?;
        rename_no_replace(
            &temporary_directory,
            &projects_directory.join(id.to_string()),
        )?;
        sync_directory(projects_directory)?;
        Ok(project)
    }

    /// Renames a visible project only when its file still has the expected revision.
    pub fn rename_project(
        &mut self,
        id: ProjectId,
        expected_revision: FileRevision,
        new_name: &str,
    ) -> Result<ProjectManifest, Error> {
        let projects_directory = &self.projects_path();
        if id == ProjectId::Default {
            return Err(Error::invalid_request("default project cannot be renamed"));
        }
        if new_name.trim().is_empty() {
            return Err(Error::invalid_request("project name must not be empty"));
        }
        let project_directory = projects_directory.join(id.to_string());
        ProjectManifest::read(&project_directory, id, self.manifest().id)?;
        let manifest_toml = encode(id, new_name)?;
        let revision = revision::replace_definition_file(
            &project_directory.join(MANIFEST),
            expected_revision,
            manifest_toml.as_bytes(),
        )?;
        Ok(ProjectManifest {
            workspace_id: self.manifest().id,
            id,
            name: new_name.to_owned(),
            revision,
        })
    }

    /// Lists valid visible projects in stable ID order and reports damaged entries.
    pub fn projects(&self) -> Result<ProjectListing, Error> {
        let projects_directory = &self.projects_path();
        validate_private_path(projects_directory, false)?;
        let mut listing = ProjectListing {
            items: Vec::new(),
            issues: Vec::new(),
        };
        for entry in fs::read_dir(projects_directory).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                listing.issues.push(ProjectIssue::Invalid {
                    id: None,
                    code: ErrorCode::InvalidConfig,
                });
                continue;
            };
            if name == "default" {
                continue;
            }
            if let Some(suffix) = name.strip_prefix(".creating-") {
                listing.issues.push(ProjectIssue::InterruptedCreation {
                    id: suffix
                        .parse::<ProjectId>()
                        .ok()
                        .filter(|id| *id != ProjectId::Default),
                });
                continue;
            }
            match name.parse::<ProjectId>() {
                Ok(id) => match ProjectManifest::read(&entry.path(), id, self.manifest().id) {
                    Ok(project) => listing.items.push(project),
                    Err(error) => listing.issues.push(ProjectIssue::Invalid {
                        id: Some(id),
                        code: error.code,
                    }),
                },
                Err(_) => listing.issues.push(ProjectIssue::Invalid {
                    id: None,
                    code: ErrorCode::InvalidConfig,
                }),
            }
        }
        listing.items.sort_by_key(|project| project.id);
        listing.issues.sort_by_key(|issue| match issue {
            ProjectIssue::Invalid { id, .. } | ProjectIssue::InterruptedCreation { id } => *id,
        });
        Ok(listing)
    }
}

fn encode(id: ProjectId, name: &str) -> Result<String, Error> {
    toml::to_string(&RawProjectManifest {
        schema_version: 1,
        id: id.to_string(),
        name: name.to_owned(),
    })
    .map_err(|error| Error::critical(error.to_string()))
}

fn io_error(error: std::io::Error) -> Error {
    Error::invalid_config(format!("project: {error}"))
}
