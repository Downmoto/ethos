//! Startup discovery of portable workspaces and isolated child failures.

use super::{
    WorkspaceId,
    owner::{TEMP_MAGIC, TEMP_MARKER, TEMP_PREFIX, WorkspaceOwner, sync_directory},
};
use ethos_core::{Error, ErrorCode, home::validate_private_path};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// A workspace that could not be exposed, without a filesystem path in status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkspaceIssue {
    pub resource_id: Option<WorkspaceId>,
    pub code: ErrorCode,
}

/// Workspaces held by this instance and failures isolated during discovery.
pub struct WorkspaceRegistry {
    owners: BTreeMap<WorkspaceId, WorkspaceOwner>,
    issues: Vec<WorkspaceIssue>,
}

impl WorkspaceRegistry {
    /// Scans a private root, removes identified interrupted creations, and opens valid children.
    pub fn discover(root: &Path) -> Result<Self, Error> {
        validate_private_path(root, false)?;
        let mut owners = BTreeMap::new();
        let mut issues = Vec::new();
        for entry in fs::read_dir(root).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                tracing::warn!("invalid workspace directory name");
                issues.push(invalid_name());
                continue;
            };
            if let Some(suffix) = name.strip_prefix(TEMP_PREFIX) {
                match suffix.parse::<WorkspaceId>() {
                    Ok(id) if identifiable_temporary(&entry.path()) => {
                        tracing::warn!(workspace_id = %id, "discarding interrupted workspace creation");
                        fs::remove_dir_all(entry.path()).map_err(io_error)?;
                        sync_directory(root)?;
                    }
                    _ => {
                        tracing::warn!("unidentified temporary workspace directory");
                        issues.push(invalid_name());
                    }
                }
                continue;
            }
            let Ok(id) = name.parse::<WorkspaceId>() else {
                tracing::warn!("invalid workspace directory name");
                issues.push(invalid_name());
                continue;
            };
            match WorkspaceOwner::open(root, id) {
                Ok(owner) => {
                    owners.insert(id, owner);
                }
                Err(error) => {
                    tracing::warn!(workspace_id = %id, error = %error, "isolated workspace");
                    issues.push(WorkspaceIssue {
                        resource_id: Some(id),
                        code: error.code,
                    });
                }
            }
        }
        Ok(Self { owners, issues })
    }

    /// Returns one workspace only when it passed all startup checks.
    pub fn get(&self, id: WorkspaceId) -> Option<&WorkspaceOwner> {
        self.owners.get(&id)
    }

    /// Lists owned workspace IDs in stable order.
    pub fn ids(&self) -> impl Iterator<Item = WorkspaceId> + '_ {
        self.owners.keys().copied()
    }

    /// Returns isolated failures for lifecycle health publication.
    pub fn issues(&self) -> &[WorkspaceIssue] {
        &self.issues
    }

    /// Closes every workspace database before releasing its lock.
    pub fn close(self) -> Result<(), Error> {
        let mut first_error = None;
        for (_, owner) in self.owners {
            if let Err(error) = owner.close() {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

fn identifiable_temporary(path: &Path) -> bool {
    if validate_private_path(path, false).is_err() {
        return false;
    }
    let marker = path.join(TEMP_MARKER);
    validate_private_path(&marker, true).is_ok()
        && fs::read(marker).is_ok_and(|bytes| bytes == TEMP_MAGIC)
}

fn invalid_name() -> WorkspaceIssue {
    WorkspaceIssue {
        resource_id: None,
        code: ErrorCode::InvalidConfig,
    }
}

fn io_error(error: std::io::Error) -> Error {
    Error::new(
        ErrorCode::CriticalFailure,
        format!("workspace registry: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    fn root() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ethos-workspace-registry-{}",
            WorkspaceId::generate()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        path
    }

    #[test]
    fn isolates_bad_children_while_opening_healthy_workspaces() {
        let root = root();
        let good = WorkspaceOwner::create(&root, "Good").unwrap();
        let good_id = good.manifest().id;
        good.close().unwrap();
        let bad = WorkspaceOwner::create(&root, "Bad").unwrap();
        let bad_id = bad.manifest().id;
        bad.close().unwrap();
        fs::write(
            root.join(bad_id.to_string()).join("workspace.toml"),
            b"invalid",
        )
        .unwrap();
        fs::create_dir(root.join("bad-name")).unwrap();
        let registry = WorkspaceRegistry::discover(&root).unwrap();
        assert_eq!(registry.ids().collect::<Vec<_>>(), vec![good_id]);
        assert!(registry.get(good_id).is_some());
        assert!(registry.get(bad_id).is_none());
        assert!(registry.issues().contains(&WorkspaceIssue {
            resource_id: Some(bad_id),
            code: ErrorCode::InvalidConfig,
        }));
        assert!(registry.issues().contains(&invalid_name()));
        registry.close().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn removes_only_identifiable_interrupted_creations() {
        let root = root();
        let id = WorkspaceId::generate();
        let temporary = root.join(format!("{TEMP_PREFIX}{id}"));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&temporary)
            .unwrap();
        let mut marker = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(temporary.join(TEMP_MARKER))
            .unwrap();
        marker.write_all(TEMP_MAGIC).unwrap();
        marker.sync_all().unwrap();
        let unknown = root.join(format!("{TEMP_PREFIX}{}", WorkspaceId::generate()));
        fs::DirBuilder::new().mode(0o700).create(&unknown).unwrap();
        let registry = WorkspaceRegistry::discover(&root).unwrap();
        assert!(!temporary.exists());
        assert!(unknown.exists());
        assert_eq!(registry.issues(), &[invalid_name()]);
        registry.close().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unsafe_root_is_a_bootstrap_failure() {
        let root = root();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(WorkspaceRegistry::discover(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
