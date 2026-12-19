//! Physical workspace ownership and validation under one held file lock.

use super::{
    WorkspaceId, WorkspaceManifest,
    agent::{AgentDefinition, AgentId, AgentListing, AgentSpec},
    database::WorkspaceDatabase,
    file_ops::{create_directory, io_error, rename_no_replace, sync_directory, write_private},
    project::{ProjectId, ProjectListing, ProjectManifest},
    request::{RequestCompletion, RequestSnapshot, StoredSummary, SummaryDraft},
    revision::{self, FileRevision},
    session::{Session, SessionId, SessionPage},
    turn::{TurnAdmission, TurnId, TurnUpdate},
    usage::{UsageFilter, UsageRequest, UsageTotals},
};
use ethos_core::{Error, ErrorCode, config::Provider, home::validate_private_path};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use tokio::sync::watch;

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
    _lock: File,
    turn_changes: HashMap<TurnId, watch::Sender<()>>,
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
            _lock: lock,
            turn_changes: HashMap::new(),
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
            _lock: lock,
            turn_changes: HashMap::new(),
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
        ProjectManifest::rename(
            &self.path.join(PROJECTS),
            self.manifest.id,
            id,
            expected_revision,
            new_name,
        )
    }

    /// Creates an agent definition owned by this workspace.
    pub fn create_agent(&mut self, input: AgentSpec) -> Result<AgentDefinition, Error> {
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
        input: AgentSpec,
    ) -> Result<AgentDefinition, Error> {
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

    /// Reads one SQL-backed page, after validating an optional project filter.
    pub fn session_page(
        &self,
        project_id: Option<ProjectId>,
        cursor: Option<SessionId>,
    ) -> Result<SessionPage, Error> {
        if let Some(id) = project_id {
            self.project(id)?;
        }
        self.database
            .page_sessions(self.manifest.id, project_id, cursor)
    }

    /// Reads session metadata from this workspace.
    pub fn session(&self, id: SessionId) -> Result<Session, Error> {
        self.database.get_session(self.manifest.id, id)
    }

    /// Check replay and session availability before resolving a possibly changed agent or credential.
    /// Admission repeats the check in its write transaction.
    pub fn check_turn_admission(
        &self,
        session: SessionId,
        key: &str,
        text: &str,
    ) -> Result<Option<TurnId>, Error> {
        self.database.check_turn_admission(session, key, text)
    }

    pub fn turn(&self, session: SessionId, turn: TurnId) -> Result<super::turn::TurnStatus, Error> {
        self.database.turn(session, turn)
    }

    /// Inspect terminal state without assembling the entire output.
    pub fn turn_terminal(&self, session: SessionId, turn: TurnId) -> Result<bool, Error> {
        self.database.turn_terminal(session, turn)
    }

    /// The page read and registration share the workspace lock. Finished turns
    /// only need replay, even when their history spans multiple pages.
    pub fn subscribe_turn(
        &mut self,
        session: SessionId,
        turn: TurnId,
        after: Option<u64>,
    ) -> Result<(super::turn::EventPage, Option<watch::Receiver<()>>), Error> {
        let page = self.turn_events(session, turn, after)?;
        let changes = (!page.terminal).then(|| {
            self.turn_changes
                .entry(turn)
                .or_insert_with(|| watch::channel(()).0)
                .subscribe()
        });
        Ok((page, changes))
    }

    fn notify_turn(&mut self, turn: TurnId, terminal: bool) {
        if let Some(changes) = self.turn_changes.get(&turn)
            && (changes.send(()).is_err() || terminal)
        {
            self.turn_changes.remove(&turn);
        }
    }

    pub fn turn_events(
        &self,
        session: SessionId,
        turn: TurnId,
        after: Option<u64>,
    ) -> Result<super::turn::EventPage, Error> {
        self.database.turn_events(session, turn, after)
    }

    /// Claims the session and records the original input and prepared definition together.
    pub fn admit_turn(
        &mut self,
        id: SessionId,
        idempotency_key: &str,
        input: &str,
        definition: &AgentDefinition,
        provider: &Provider,
    ) -> Result<TurnAdmission, Error> {
        let session = self.session(id)?;
        self.database
            .admit_turn(&session, idempotency_key, input, definition, provider)
    }

    /// Persist one attempt and its exact snapshot before sending the prepared body.
    pub fn prepare_request(
        &mut self,
        session: SessionId,
        turn: TurnId,
        snapshot: RequestSnapshot<'_>,
    ) -> Result<String, Error> {
        self.database.prepare_request(session, turn, snapshot)
    }

    /// Finish an intermediate summary without completing the parent turn.
    pub fn complete_summary(
        &mut self,
        session: SessionId,
        turn: TurnId,
        result: RequestCompletion<'_>,
        summary: &SummaryDraft,
    ) -> Result<(), Error> {
        self.database
            .complete_summary(session, turn, result, summary)?;
        self.notify_turn(turn, false);
        Ok(())
    }

    pub fn usage_totals(&self, filter: &UsageFilter) -> Result<UsageTotals, Error> {
        self.database.usage_totals(filter)
    }

    pub fn usage_requests(
        &self,
        filter: &UsageFilter,
        after: Option<uuid::Uuid>,
        limit: usize,
    ) -> Result<Vec<UsageRequest>, Error> {
        self.database
            .usage_requests(self.manifest.id, filter, after, limit)
    }

    /// Return raw session events in ascending durable sequence order.
    pub fn session_events(
        &self,
        session: SessionId,
        after: Option<u64>,
    ) -> Result<super::session::SessionEventPage, Error> {
        self.session(session)?;
        self.database.session_events(session, after)
    }

    /// Preserve inspection when the original agent definition has since disappeared.
    pub fn turn_context(
        &self,
        session: SessionId,
        turn: TurnId,
    ) -> Result<super::turn::TurnContext, Error> {
        let mut context = self.database.turn_context(session, turn)?;
        context.current_revision = match self.agent(context.agent_id.parse()?) {
            Ok(agent) => Some(agent.revision.to_string()),
            Err(error) if matches!(error.code, ErrorCode::NotFound | ErrorCode::InvalidConfig) => {
                None
            }
            Err(error) => return Err(error),
        };
        Ok(context)
    }

    /// Read the conversation while the workspace worker holds exclusive access.
    pub fn turn_history(
        &self,
        session: SessionId,
        turn: TurnId,
    ) -> Result<Vec<super::turn::HistoryEvent>, Error> {
        self.database.turn_history(session, turn)
    }

    /// Inspect complete summary lineage, including superseded records.
    pub fn summaries(&self, session: SessionId) -> Result<Vec<StoredSummary>, Error> {
        self.session(session)?;
        self.database.summaries(session)
    }

    /// Close a failed attempt before a retry proven safe by the transport.
    pub fn fail_attempt(
        &mut self,
        session: SessionId,
        turn: TurnId,
        request: &str,
        code: &str,
    ) -> Result<(), Error> {
        self.database.fail_attempt(session, turn, request, code)
    }

    /// Commit a turn update before notifying any followers.
    pub fn update_turn(
        &mut self,
        session: SessionId,
        turn: TurnId,
        update: TurnUpdate<'_>,
    ) -> Result<(), Error> {
        use TurnUpdate::*;
        let terminal = match update {
            Prepare(_) | StartStreaming { .. } | Output { .. } => false,
            Complete(_)
            | FailPreparation { .. }
            | RejectResponse { .. }
            | Fail { .. }
            | Cancel
            | Interrupt => true,
        };
        let publishes = !matches!(update, Output { text: "", .. });
        self.database.update_turn(session, turn, update)?;
        if publishes {
            self.notify_turn(turn, terminal);
        }
        Ok(())
    }

    /// Reconcile unfinished work before accepting submissions after a restart.
    pub fn recover_turns(&mut self) -> Result<(), Error> {
        self.database.recover_turns()?;
        for (_, changes) in self.turn_changes.drain() {
            changes.send_replace(());
        }
        Ok(())
    }

    /// Adds an internal history row and advances the session revision together.
    pub fn append_session_event(
        &mut self,
        id: SessionId,
        expected_revision: i64,
        kind: &str,
        payload_json: &str,
    ) -> Result<Session, Error> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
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
