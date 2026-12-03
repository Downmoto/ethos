//! Physical workspace ownership and validation under one held file lock.

use super::{
    WorkspaceId, WorkspaceManifest,
    agent::{AgentDefinition, AgentId, AgentInput, AgentListing},
    database::WorkspaceDatabase,
    project::{ProjectId, ProjectListing, ProjectManifest},
    revision::{self, FileRevision},
    session::{Session, SessionId},
};
use ethos_core::{Error, ErrorCode, home::validate_private_path};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const LOCK: &str = "workspace.lock";
const MANIFEST: &str = "workspace.toml";
const DATABASE: &str = "workspace.sqlite";
const AGENTS: &str = "agents";
const PROJECTS: &str = "projects";
const DEFAULT_PROJECT: &str = "default";
const PROJECT_MANIFEST: &str = "project.toml";
const FILES: &str = "files";
pub(super) const TEMP_PREFIX: &str = ".creating-";
pub(super) const TEMP_MARKER: &str = ".ethos-incomplete";
pub(super) const TEMP_MAGIC: &[u8] = b"ethos-workspace-create-v1\n";

/// One validated workspace, held until its database and lock are released.
pub struct WorkspaceOwner {
    manifest: WorkspaceManifest,
    database: WorkspaceDatabase,
    path: PathBuf,
    mutation_lock: Mutex<()>,
    _lock: File,
}

impl WorkspaceOwner {
    /// Builds an unpublished workspace, then atomically publishes and owns it.
    pub fn create(root: &Path, name: &str) -> Result<Self, Error> {
        validate_private_path(root, false)?;
        let id = WorkspaceId::generate();
        let manifest = WorkspaceManifest::new(id, name)?;
        let temporary = root.join(format!("{TEMP_PREFIX}{id}"));
        let published = root.join(id.to_string());
        create_directory(&temporary)?;
        write_private(&temporary.join(TEMP_MARKER), TEMP_MAGIC)?;
        let lock = write_private(&temporary.join(LOCK), b"")?;
        lock.try_lock().map_err(|error| io_error(error.into()))?;
        write_private(&temporary.join(MANIFEST), manifest.to_toml()?.as_bytes())?;
        let agents = temporary.join(AGENTS);
        create_directory(&agents)?;
        let projects = temporary.join(PROJECTS);
        create_directory(&projects)?;
        let default = projects.join(DEFAULT_PROJECT);
        create_directory(&default)?;
        write_private(
            &default.join(PROJECT_MANIFEST),
            b"schema_version = 1\nid = \"default\"\nname = \"Default\"\n",
        )?;
        let files = default.join(FILES);
        create_directory(&files)?;
        WorkspaceDatabase::create(&temporary.join(DATABASE), id)?.close()?;
        for directory in [&files, &default, &projects, &agents, &temporary] {
            sync_directory(directory)?;
        }
        rename_no_replace(&temporary, &published)?;
        sync_directory(root).map_err(|_| {
            Error::new(
                ErrorCode::CriticalFailure,
                format!("workspace {id} was published but its directory sync failed"),
            )
        })?;
        fs::remove_file(published.join(TEMP_MARKER)).map_err(|error| {
            Error::new(
                ErrorCode::CriticalFailure,
                format!(
                    "workspace {id} was published but its marker could not be removed: {error}"
                ),
            )
        })?;
        sync_directory(&published).map_err(|_| {
            Error::new(
                ErrorCode::CriticalFailure,
                format!("workspace {id} was published but its marker removal could not be synced"),
            )
        })?;
        let database = WorkspaceDatabase::open(&published.join(DATABASE), id).map_err(|error| {
            Error::new(
                error.code,
                format!(
                    "workspace {id} was published but cannot be opened: {}",
                    error.message
                ),
            )
        })?;
        Ok(Self {
            manifest,
            database,
            path: published,
            mutation_lock: Mutex::new(()),
            _lock: lock,
        })
    }

    /// Opens a discovered workspace without creating or replacing missing files.
    pub fn open(root: &Path, id: WorkspaceId) -> Result<Self, Error> {
        validate_private_path(root, false)?;
        let path = root.join(id.to_string());
        validate_private_path(&path, false)?;
        let lock_path = path.join(LOCK);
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
        let manifest_path = path.join(MANIFEST);
        validate_private_path(&manifest_path, true)?;
        let manifest_bytes = revision::read_definition_file(&manifest_path)?;
        let manifest_toml = std::str::from_utf8(&manifest_bytes)
            .map_err(|_| Error::new(ErrorCode::InvalidConfig, "workspace.toml is not UTF-8"))?;
        let manifest = WorkspaceManifest::parse(manifest_toml, id)?;
        let agents = path.join(AGENTS);
        validate_private_path(&agents, false)?;
        let projects = path.join(PROJECTS);
        validate_private_path(&projects, false)?;
        let default = projects.join(DEFAULT_PROJECT);
        validate_private_path(&default, false)?;
        validate_private_path(&default.join(PROJECT_MANIFEST), true)?;
        validate_private_path(&default.join(FILES), false)?;
        ProjectManifest::read(&default, ProjectId::Default, id)?;
        let database_path = path.join(DATABASE);
        validate_private_path(&database_path, true)?;
        let database = WorkspaceDatabase::open(&database_path, id)?;
        Ok(Self {
            manifest,
            database,
            path,
            mutation_lock: Mutex::new(()),
            _lock: lock,
        })
    }

    /// Returns the verified, portable workspace metadata.
    pub fn manifest(&self) -> &WorkspaceManifest {
        &self.manifest
    }

    /// Reads the current workspace manifest, including human edits made since startup.
    pub fn current_manifest(&self) -> Result<WorkspaceManifest, Error> {
        let manifest_path = self.path.join(MANIFEST);
        let bytes = revision::read_definition_file(&manifest_path)?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| Error::new(ErrorCode::InvalidConfig, "workspace.toml is not UTF-8"))?;
        WorkspaceManifest::parse(text, self.manifest.id)
    }

    /// Renames this workspace if its manifest still has the expected revision.
    pub fn rename_workspace(
        &mut self,
        expected_revision: FileRevision,
        new_name: &str,
    ) -> Result<WorkspaceManifest, Error> {
        let _mutation = self.mutation_lock.lock().unwrap();
        self.current_manifest()?;
        let mut renamed = WorkspaceManifest::new(self.manifest.id, new_name)?;
        let manifest_toml = renamed.to_toml()?;
        renamed.revision = revision::replace_definition_file(
            &self.path.join(MANIFEST),
            expected_revision,
            manifest_toml.as_bytes(),
        )?;
        self.manifest = renamed.clone();
        Ok(renamed)
    }

    /// Creates a visible project inside this workspace.
    pub fn create_project(&mut self, name: &str) -> Result<ProjectManifest, Error> {
        let _mutation = self.mutation_lock.lock().unwrap();
        ProjectManifest::create(&self.path.join(PROJECTS), self.manifest.id, name)
    }

    /// Reads a project by its validated ID, including the hidden default.
    pub fn project(&self, id: ProjectId) -> Result<ProjectManifest, Error> {
        ProjectManifest::read(
            &self.path.join(PROJECTS).join(id.to_string()),
            id,
            self.manifest.id,
        )
    }

    /// Lists valid visible projects in stable ID order and reports damaged entries.
    pub fn projects(&self) -> Result<ProjectListing, Error> {
        ProjectManifest::list(&self.path.join(PROJECTS), self.manifest.id)
    }

    /// Renames a visible project only when its file still has the expected revision.
    pub fn rename_project(
        &mut self,
        id: ProjectId,
        expected_revision: FileRevision,
        new_name: &str,
    ) -> Result<ProjectManifest, Error> {
        let _mutation = self.mutation_lock.lock().unwrap();
        ProjectManifest::rename(
            &self.path.join(PROJECTS),
            self.manifest.id,
            id,
            expected_revision,
            new_name,
        )
    }

    /// Creates an agent definition owned by this workspace.
    pub fn create_agent(&mut self, input: AgentInput) -> Result<AgentDefinition, Error> {
        let _mutation = self.mutation_lock.lock().unwrap();
        AgentDefinition::create(&self.path.join(AGENTS), self.manifest.id, input)
    }

    /// Reads one saved agent from this workspace.
    pub fn agent(&self, id: AgentId) -> Result<AgentDefinition, Error> {
        AgentDefinition::read(&self.path.join(AGENTS), self.manifest.id, id)
    }

    /// Lists valid agents and identifies invalid files without hiding valid ones.
    pub fn agents(&self) -> Result<AgentListing, Error> {
        AgentDefinition::list(&self.path.join(AGENTS), self.manifest.id)
    }

    /// Replaces an agent definition when its file revision still matches.
    pub fn replace_agent(
        &mut self,
        id: AgentId,
        expected_revision: FileRevision,
        input: AgentInput,
    ) -> Result<AgentDefinition, Error> {
        let _mutation = self.mutation_lock.lock().unwrap();
        AgentDefinition::replace(
            &self.path.join(AGENTS),
            self.manifest.id,
            id,
            expected_revision,
            input,
        )
    }

    /// Creates a session only after validating both file-backed references here.
    pub fn create_session(
        &mut self,
        project_id: Option<ProjectId>,
        agent_id: AgentId,
    ) -> Result<Session, Error> {
        let _mutation = self.mutation_lock.lock().unwrap();
        let project_id = project_id.unwrap_or(ProjectId::Default);
        self.project(project_id)?;
        self.agent(agent_id)?;
        self.database
            .create_session(self.manifest.id, project_id, agent_id)
    }

    /// Lists sessions in this workspace, optionally for one existing project.
    pub fn sessions(&self, project_id: Option<ProjectId>) -> Result<Vec<Session>, Error> {
        if let Some(id) = project_id {
            self.project(id)?;
        }
        self.database.list_sessions(self.manifest.id, project_id)
    }

    /// Reads session metadata from this workspace.
    pub fn session(&self, id: SessionId) -> Result<Session, Error> {
        self.database.get_session(self.manifest.id, id)
    }

    /// Adds an internal history row and advances the session revision together.
    pub fn append_session_event(
        &mut self,
        id: SessionId,
        expected_revision: i64,
        kind: &str,
        payload_json: &str,
    ) -> Result<Session, Error> {
        let _mutation = self.mutation_lock.lock().unwrap();
        self.database
            .append_event(self.manifest.id, id, expected_revision, kind, payload_json)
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

pub(super) fn create_directory(path: &Path) -> Result<(), Error> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(io_error)
}

pub(super) fn write_private(path: &Path, bytes: &[u8]) -> Result<File, Error> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(io_error)?;
    file.write_all(bytes).map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    Ok(file)
}

pub(super) fn sync_directory(path: &Path) -> Result<(), Error> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(io_error)
}

pub(super) fn rename_no_replace(from: &Path, to: &Path) -> Result<(), Error> {
    let from = std::ffi::CString::new(from.as_os_str().as_bytes()).map_err(|_| {
        Error::new(
            ErrorCode::InvalidRequest,
            "workspace path contains a NUL byte",
        )
    })?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes()).map_err(|_| {
        Error::new(
            ErrorCode::InvalidRequest,
            "workspace path contains a NUL byte",
        )
    })?;
    // Both paths remain valid C strings for the duration of the platform call.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io_error(std::io::Error::last_os_error()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn fixture() -> (std::path::PathBuf, WorkspaceId) {
        let root =
            std::env::temp_dir().join(format!("ethos-workspace-owner-{}", WorkspaceId::generate()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let owner = WorkspaceOwner::create(&root, "Research").unwrap();
        let id = owner.manifest().id;
        owner.close().unwrap();
        (root, id)
    }

    #[test]
    fn owner_holds_lock_and_verified_database() {
        let (root, id) = fixture();
        let owner = WorkspaceOwner::open(&root, id).unwrap();
        assert_eq!(owner.manifest().name, "Research");
        let path = root.join(id.to_string());
        for relative in [
            "agents",
            "projects",
            "projects/default",
            "projects/default/files",
        ] {
            assert_eq!(
                fs::metadata(path.join(relative))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        assert_eq!(
            WorkspaceOwner::open(&root, id).err().unwrap().code,
            ErrorCode::InstanceBusy
        );
        owner.close().unwrap();
        WorkspaceOwner::open(&root, id).unwrap().close().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publication_does_not_replace_an_existing_directory() {
        let (root, id) = fixture();
        let source = root.join(".creating-collision");
        create_directory(&source).unwrap();
        let published = root.join(id.to_string());
        assert!(rename_no_replace(&source, &published).is_err());
        assert!(source.exists());
        assert!(published.join(MANIFEST).exists());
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
