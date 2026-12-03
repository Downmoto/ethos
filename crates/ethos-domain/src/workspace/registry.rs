//! Startup discovery of portable workspaces and isolated child failures.

use super::{
    WorkspaceId,
    owner::{TEMP_MAGIC, TEMP_MARKER, TEMP_PREFIX, WorkspaceOwner, sync_directory},
};
use ethos_core::{Error, ErrorCode, home::validate_private_path};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// A workspace that could not be exposed, without a filesystem path in status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkspaceIssue {
    pub resource_id: Option<WorkspaceId>,
    pub code: ErrorCode,
}

/// Workspaces held by this instance and failures isolated during discovery.
pub struct WorkspaceRegistry {
    owners: BTreeMap<WorkspaceId, Arc<WorkspaceCell>>,
    issues: Vec<WorkspaceIssue>,
}

/// Independent owner access; closing removes the owner before releasing its lock.
pub struct WorkspaceCell(Mutex<Option<WorkspaceOwner>>);

impl WorkspaceCell {
    fn new(owner: WorkspaceOwner) -> Self {
        Self(Mutex::new(Some(owner)))
    }

    /// Runs one synchronous domain operation while holding only this workspace.
    pub fn with_owner<T>(
        &self,
        operation: impl FnOnce(&mut WorkspaceOwner) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut guard = self.0.lock().map_err(|_| {
            Error::new(
                ErrorCode::CriticalFailure,
                "workspace owner lock is poisoned",
            )
        })?;
        let owner = guard
            .as_mut()
            .ok_or_else(|| Error::new(ErrorCode::Unavailable, "workspace is closed"))?;
        operation(owner)
    }

    fn close(&self) -> Result<(), Error> {
        let mut guard = self.0.lock().map_err(|_| {
            Error::new(
                ErrorCode::CriticalFailure,
                "workspace owner lock is poisoned",
            )
        })?;
        if let Some(owner) = guard.take() {
            owner.close()?;
        }
        Ok(())
    }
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
                    if marker_matches(&entry.path()) {
                        tracing::warn!(workspace_id = %id, "finished interrupted workspace publication");
                        let path = entry.path();
                        if let Err(error) = fs::remove_file(path.join(TEMP_MARKER))
                            .map_err(io_error)
                            .and_then(|()| sync_directory(&path))
                        {
                            tracing::warn!(workspace_id = %id, error = %error, "could not clear workspace marker");
                        }
                    }
                    owners.insert(id, Arc::new(WorkspaceCell::new(owner)));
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
    pub fn get(&self, id: WorkspaceId) -> Option<Arc<WorkspaceCell>> {
        self.owners.get(&id).cloned()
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
        for (_, cell) in self.owners {
            if let Err(error) = cell.close() {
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
    marker_matches(path) || fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

fn marker_matches(path: &Path) -> bool {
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
    use std::sync::mpsc;
    use std::time::Duration;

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
        fs::write(unknown.join("unrecognised-data"), b"keep this").unwrap();
        let empty = root.join(format!("{TEMP_PREFIX}{}", WorkspaceId::generate()));
        fs::DirBuilder::new().mode(0o700).create(&empty).unwrap();
        let registry = WorkspaceRegistry::discover(&root).unwrap();
        assert!(!temporary.exists());
        assert!(!empty.exists());
        assert!(unknown.exists());
        assert_eq!(registry.issues(), &[invalid_name()]);
        registry.close().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completes_a_published_workspace_left_with_its_marker() {
        let root = root();
        let owner = WorkspaceOwner::create(&root, "Published").unwrap();
        let id = owner.manifest().id;
        owner.close().unwrap();
        let path = root.join(id.to_string());
        let marker = path.join(TEMP_MARKER);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&marker)
            .unwrap();
        file.write_all(TEMP_MAGIC).unwrap();
        file.sync_all().unwrap();
        let registry = WorkspaceRegistry::discover(&root).unwrap();
        assert!(registry.get(id).is_some());
        assert!(!marker.exists());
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

    #[test]
    fn swapped_and_missing_databases_are_isolated() {
        let root = root();
        let first = WorkspaceOwner::create(&root, "First").unwrap();
        let first_id = first.manifest().id;
        first.close().unwrap();
        let second = WorkspaceOwner::create(&root, "Second").unwrap();
        let second_id = second.manifest().id;
        second.close().unwrap();
        let first_db = root.join(first_id.to_string()).join("workspace.sqlite");
        let second_db = root.join(second_id.to_string()).join("workspace.sqlite");
        let temporary = root.join("swap.sqlite");
        fs::rename(&first_db, &temporary).unwrap();
        fs::rename(&second_db, &first_db).unwrap();
        fs::rename(&temporary, &second_db).unwrap();
        let registry = WorkspaceRegistry::discover(&root).unwrap();
        assert!(registry.get(first_id).is_none());
        assert!(registry.get(second_id).is_none());
        assert_eq!(registry.issues().len(), 2);
        registry.close().unwrap();

        fs::rename(&first_db, &temporary).unwrap();
        fs::rename(&second_db, &first_db).unwrap();
        fs::rename(&temporary, &second_db).unwrap();
        fs::remove_file(&second_db).unwrap();
        let registry = WorkspaceRegistry::discover(&root).unwrap();
        assert!(registry.get(first_id).is_some());
        assert!(registry.get(second_id).is_none());
        assert!(registry.issues().contains(&WorkspaceIssue {
            resource_id: Some(second_id),
            code: ErrorCode::InvalidConfig,
        }));
        registry.close().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspaces_lock_independently_and_close_retained_cells() {
        let root = root();
        let first = WorkspaceOwner::create(&root, "First").unwrap();
        let first_id = first.manifest().id;
        first.close().unwrap();
        let second = WorkspaceOwner::create(&root, "Second").unwrap();
        let second_id = second.manifest().id;
        second.close().unwrap();
        let registry = WorkspaceRegistry::discover(&root).unwrap();
        let first = registry.get(first_id).unwrap();
        let second = registry.get(second_id).unwrap();
        let (held_sender, held_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let first_thread = std::thread::spawn(move || {
            first
                .with_owner(|_| {
                    held_sender.send(()).unwrap();
                    release_receiver.recv().unwrap();
                    Ok(())
                })
                .unwrap();
        });
        held_receiver.recv().unwrap();
        let (done_sender, done_receiver) = mpsc::channel();
        let second_for_thread = Arc::clone(&second);
        let second_thread = std::thread::spawn(move || {
            second_for_thread
                .with_owner(|owner| {
                    done_sender.send(owner.manifest().id).unwrap();
                    Ok(())
                })
                .unwrap();
        });
        let completed = done_receiver.recv_timeout(Duration::from_secs(1));
        release_sender.send(()).unwrap();
        first_thread.join().unwrap();
        second_thread.join().unwrap();
        assert_eq!(completed.unwrap(), second_id);
        registry.close().unwrap();
        assert_eq!(
            second.with_owner(|_| Ok(())).unwrap_err().code,
            ErrorCode::Unavailable
        );
        fs::remove_dir_all(root).unwrap();
    }
}
