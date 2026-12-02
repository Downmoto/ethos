//! Project identity and file-backed definitions within one workspace.

use super::{
    WorkspaceId,
    owner::{create_directory, rename_no_replace, sync_directory, write_private},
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
        let id = Uuid::parse_str(text)
            .map_err(|_| Error::new(ErrorCode::InvalidRequest, "invalid project ID"))?;
        if id.to_string() != text {
            return Err(Error::new(ErrorCode::InvalidRequest, "invalid project ID"));
        }
        Ok(Self::Visible(id))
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
        let raw: RawProjectManifest = toml::from_str(text)
            .map_err(|error| Error::new(ErrorCode::InvalidConfig, error.to_string()))?;
        let id: ProjectId = raw
            .id
            .parse()
            .map_err(|_| Error::new(ErrorCode::InvalidConfig, "project.toml has an invalid ID"))?;
        if raw.schema_version != 1
            || id != expected_id
            || raw.name.trim().is_empty()
            || (id == ProjectId::Default && raw.name != "Default")
        {
            return Err(Error::new(ErrorCode::InvalidConfig, "invalid project.toml"));
        }
        Ok(Self {
            workspace_id,
            id,
            name: raw.name,
        })
    }

    /// Reads an existing project without following a symlink or creating files.
    pub(super) fn read(
        path: &Path,
        id: ProjectId,
        workspace_id: WorkspaceId,
    ) -> Result<Self, Error> {
        validate_private_path(path, false)?;
        let manifest = path.join(MANIFEST);
        validate_private_path(&manifest, true)?;
        validate_private_path(&path.join(FILES), false)?;
        let text = fs::read_to_string(manifest).map_err(io_error)?;
        Self::parse(&text, workspace_id, id)
    }

    pub(super) fn create(
        root: &Path,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<Self, Error> {
        validate_private_path(root, false)?;
        if name.trim().is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "project name must not be empty",
            ));
        }
        let id = ProjectId::Visible(Uuid::new_v4());
        let project = Self {
            workspace_id,
            id,
            name: name.to_owned(),
        };
        let temporary = root.join(format!(".creating-{id}"));
        create_directory(&temporary)?;
        let text = toml::to_string(&RawProjectManifest {
            schema_version: 1,
            id: id.to_string(),
            name: project.name.clone(),
        })
        .map_err(|error| Error::new(ErrorCode::CriticalFailure, error.to_string()))?;
        write_private(&temporary.join(MANIFEST), text.as_bytes())?;
        create_directory(&temporary.join(FILES))?;
        sync_directory(&temporary.join(FILES))?;
        sync_directory(&temporary)?;
        rename_no_replace(&temporary, &root.join(id.to_string()))?;
        sync_directory(root)?;
        Ok(project)
    }

    pub(super) fn list(root: &Path, workspace_id: WorkspaceId) -> Result<Vec<Self>, Error> {
        validate_private_path(root, false)?;
        let mut projects = Vec::new();
        for entry in fs::read_dir(root).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| {
                Error::new(ErrorCode::InvalidConfig, "invalid project directory name")
            })?;
            if name == "default" || name.starts_with(".creating-") {
                continue;
            }
            let id: ProjectId = name.parse().map_err(|_| {
                Error::new(ErrorCode::InvalidConfig, "invalid project directory name")
            })?;
            projects.push(Self::read(&entry.path(), id, workspace_id)?);
        }
        projects.sort_by_key(|project| project.id);
        Ok(projects)
    }
}

fn io_error(error: std::io::Error) -> Error {
    Error::new(ErrorCode::InvalidConfig, format!("project: {error}"))
}
