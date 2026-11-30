//! Physical workspace ownership and validation under one held file lock.

use super::{WorkspaceId, WorkspaceManifest, database::WorkspaceDatabase};
use ethos_core::{Error, ErrorCode, home::validate_private_path};
use std::fs::{self, File, OpenOptions};
use std::path::Path;

/// One validated workspace, held until its database and lock are released.
pub struct WorkspaceOwner {
    manifest: WorkspaceManifest,
    database: WorkspaceDatabase,
    _lock: File,
}

impl WorkspaceOwner {
    /// Opens a discovered workspace without creating or replacing missing files.
    pub fn open(root: &Path, id: WorkspaceId) -> Result<Self, Error> {
        validate_private_path(root, false)?;
        let path = root.join(id.to_string());
        validate_private_path(&path, false)?;
        let lock_path = path.join("workspace.lock");
        validate_private_path(&lock_path, true)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(io_error)?;
        lock.try_lock().map_err(|error| {
            let error: std::io::Error = error.into();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                Error::new(
                    ErrorCode::InstanceBusy,
                    "workspace is owned by another process",
                )
            } else {
                io_error(error)
            }
        })?;
        let manifest_path = path.join("workspace.toml");
        validate_private_path(&manifest_path, true)?;
        let manifest =
            WorkspaceManifest::parse(&fs::read_to_string(&manifest_path).map_err(io_error)?, id)?;
        let database_path = path.join("workspace.sqlite");
        validate_private_path(&database_path, true)?;
        let database = WorkspaceDatabase::open(&database_path, id)?;
        Ok(Self {
            manifest,
            database,
            _lock: lock,
        })
    }

    /// Returns the verified, portable workspace metadata.
    pub fn manifest(&self) -> &WorkspaceManifest {
        &self.manifest
    }

    /// Closes the database before releasing physical ownership.
    pub fn close(self) -> Result<(), Error> {
        let Self {
            database, _lock, ..
        } = self;
        database.close()
    }
}

fn io_error(error: std::io::Error) -> Error {
    Error::new(ErrorCode::InvalidConfig, format!("workspace: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};

    fn fixture() -> (std::path::PathBuf, WorkspaceId) {
        let root =
            std::env::temp_dir().join(format!("ethos-workspace-owner-{}", WorkspaceId::generate()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let id = WorkspaceId::generate();
        let path = root.join(id.to_string());
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path.join("workspace.lock"))
            .unwrap();
        let mut manifest = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path.join("workspace.toml"))
            .unwrap();
        write!(
            manifest,
            "schema_version = 1\nid = \"{id}\"\nname = \"Research\"\n"
        )
        .unwrap();
        WorkspaceDatabase::create(&path.join("workspace.sqlite"), id)
            .unwrap()
            .close()
            .unwrap();
        (root, id)
    }

    #[test]
    fn owner_holds_lock_and_verified_database() {
        let (root, id) = fixture();
        let owner = WorkspaceOwner::open(&root, id).unwrap();
        assert_eq!(owner.manifest().name, "Research");
        assert_eq!(
            WorkspaceOwner::open(&root, id).err().unwrap().code,
            ErrorCode::InstanceBusy
        );
        owner.close().unwrap();
        WorkspaceOwner::open(&root, id).unwrap().close().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_unsafe_root_and_symlinked_manifest() {
        let (root, id) = fixture();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            WorkspaceOwner::open(&root, id).err().unwrap().code,
            ErrorCode::InvalidConfig
        );
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let path = root.join(id.to_string());
        let manifest = path.join("workspace.toml");
        let backup = path.join("manifest.backup");
        fs::rename(&manifest, &backup).unwrap();
        symlink(&backup, &manifest).unwrap();
        assert_eq!(
            WorkspaceOwner::open(&root, id).err().unwrap().code,
            ErrorCode::InvalidConfig
        );
        fs::remove_dir_all(root).unwrap();
    }
}
