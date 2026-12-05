//! Workspace-local SQLite schema and identity checks.

use super::{
    WorkspaceId,
    agent::AgentId,
    project::ProjectId,
    session::{Session, SessionId, SessionPage},
};
use ethos_core::{Error, ErrorCode};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const SESSION_PAGE_SIZE: usize = 100;

/// An open workspace database tied to one verified workspace identity.
pub struct WorkspaceDatabase {
    connection: Connection,
}

impl WorkspaceDatabase {
    /// Creates version-1 schema in a new file inside an unpublished workspace.
    pub fn create(path: &Path, id: WorkspaceId) -> Result<Self, Error> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(io_error)?;
        drop(file);
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(db_error)?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(db_error)?;
        let tx = connection.transaction().map_err(db_error)?;
        tx.execute_batch(
            "CREATE TABLE workspace_meta (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                workspace_id TEXT NOT NULL
            );
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                agent_id TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                revision INTEGER NOT NULL CHECK (revision >= 0)
            );
            CREATE INDEX sessions_by_project_id ON sessions(project_id, id);
            CREATE TABLE session_events (
                session_id TEXT NOT NULL REFERENCES sessions(id),
                sequence INTEGER NOT NULL,
                kind TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                PRIMARY KEY (session_id, sequence)
            );
            PRAGMA user_version = 1;",
        )
        .map_err(db_error)?;
        tx.execute(
            "INSERT INTO workspace_meta VALUES (1, ?1)",
            params![id.to_string()],
        )
        .map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        fs::File::open(path.parent().unwrap())
            .and_then(|dir| dir.sync_all())
            .map_err(io_error)?;
        Ok(Self { connection })
    }

    /// Opens an existing database only when its schema and ID match the workspace.
    pub fn open(path: &Path, id: WorkspaceId) -> Result<Self, Error> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(db_error)?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(db_error)?;
        let version: i64 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(db_error)?;
        if version != 1 {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                format!("workspace.sqlite schema {version} is unsupported"),
            ));
        }
        let integrity: String = connection
            .pragma_query_value(None, "integrity_check", |row| row.get(0))
            .map_err(db_error)?;
        if integrity != "ok" {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                format!("workspace.sqlite integrity check: {integrity}"),
            ));
        }
        let stored: Option<String> = connection
            .query_row(
                "SELECT workspace_id FROM workspace_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        let expected = id.to_string();
        if stored.as_deref() != Some(expected.as_str()) {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "workspace.sqlite ID does not match its directory",
            ));
        }
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM workspace_meta", [], |row| row.get(0))
            .map_err(db_error)?;
        if count != 1 {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "workspace.sqlite has extra identity rows",
            ));
        }
        for query in [
            "SELECT id, project_id, agent_id, created_at, updated_at, revision FROM sessions LIMIT 0",
            "SELECT session_id, sequence, kind, payload_json, created_at FROM session_events LIMIT 0",
        ] {
            connection.prepare(query).map_err(db_error)?;
        }
        if connection
            .prepare("PRAGMA foreign_key_check")
            .map_err(db_error)?
            .exists([])
            .map_err(db_error)?
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "workspace.sqlite has broken session references",
            ));
        }
        Ok(Self { connection })
    }

    /// Inserts session metadata after its file-backed references are validated.
    pub(super) fn create_session(
        &mut self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        agent_id: AgentId,
    ) -> Result<Session, Error> {
        let id = SessionId::generate();
        self.connection.execute(
            "INSERT INTO sessions (id, project_id, agent_id, created_at, updated_at, revision)
             VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 0)",
            params![id.to_string(), project_id.to_string(), agent_id.to_string()],
        ).map_err(db_error)?;
        self.get_session(workspace_id, id)
    }

    /// Reads one session from this workspace database.
    pub(super) fn get_session(
        &self,
        workspace_id: WorkspaceId,
        id: SessionId,
    ) -> Result<Session, Error> {
        let row = self.connection.query_row(
            "SELECT id, project_id, agent_id, created_at, updated_at, revision FROM sessions WHERE id = ?1",
            params![id.to_string()],
            session_row,
        ).optional().map_err(db_error)?;
        let row = row.ok_or_else(|| Error::new(ErrorCode::NotFound, "session not found"))?;
        decode_session(workspace_id, row)
    }

    /// Lists session metadata, optionally restricted to one project.
    pub(super) fn list_sessions(
        &self,
        workspace_id: WorkspaceId,
        project_id: Option<ProjectId>,
    ) -> Result<Vec<Session>, Error> {
        let project_id = project_id.map(|id| id.to_string());
        let mut statement = self
            .connection
            .prepare(
                "SELECT id, project_id, agent_id, created_at, updated_at, revision FROM sessions
             WHERE (?1 IS NULL OR project_id = ?1) ORDER BY id",
            )
            .map_err(db_error)?;
        let rows = statement
            .query_map(params![project_id], session_row)
            .map_err(db_error)?;
        rows.map(|row| decode_session(workspace_id, row.map_err(db_error)?))
            .collect()
    }

    /// Reads at most one page plus a lookahead row in SQLite.
    pub(super) fn page_sessions(
        &self,
        workspace_id: WorkspaceId,
        project_id: Option<ProjectId>,
        cursor: Option<SessionId>,
    ) -> Result<SessionPage, Error> {
        let cursor = cursor.map_or_else(String::new, |id| id.to_string());
        let limit = (SESSION_PAGE_SIZE + 1) as i64;
        let sql = if project_id.is_some() {
            "SELECT id, project_id, agent_id, created_at, updated_at, revision FROM sessions
             WHERE project_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3"
        } else {
            "SELECT id, project_id, agent_id, created_at, updated_at, revision FROM sessions
             WHERE id > ?1 ORDER BY id LIMIT ?2"
        };
        let mut statement = self.connection.prepare(sql).map_err(db_error)?;
        let mut rows = if let Some(project_id) = project_id {
            statement
                .query(params![project_id.to_string(), cursor, limit])
                .map_err(db_error)?
        } else {
            statement.query(params![cursor, limit]).map_err(db_error)?
        };
        let mut items = Vec::new();
        while let Some(row) = rows.next().map_err(db_error)? {
            items.push(decode_session(
                workspace_id,
                session_row(row).map_err(db_error)?,
            )?);
        }
        let next_cursor = if items.len() > SESSION_PAGE_SIZE {
            items.pop();
            items.last().map(|session| session.id)
        } else {
            None
        };
        Ok(SessionPage { items, next_cursor })
    }

    /// Appends one internal event and advances the session revision atomically.
    pub(super) fn append_event(
        &mut self,
        workspace_id: WorkspaceId,
        id: SessionId,
        expected_revision: i64,
        kind: &str,
        payload_json: &str,
    ) -> Result<Session, Error> {
        let transaction = self.connection.transaction().map_err(db_error)?;
        let current: Option<i64> = transaction
            .query_row(
                "SELECT revision FROM sessions WHERE id = ?1",
                params![id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        let current =
            current.ok_or_else(|| Error::new(ErrorCode::NotFound, "session not found"))?;
        if current != expected_revision {
            return Err(Error::new(
                ErrorCode::StaleRevision,
                "session revision has changed",
            ));
        }
        let sequence: i64 = transaction
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) + 1 FROM session_events WHERE session_id = ?1",
                params![id.to_string()],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        transaction
            .execute(
                "INSERT INTO session_events (session_id, sequence, kind, payload_json, created_at)
             VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
                params![id.to_string(), sequence, kind, payload_json],
            )
            .map_err(db_error)?;
        transaction
            .execute(
                "UPDATE sessions SET revision = revision + 1,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
                params![id.to_string()],
            )
            .map_err(db_error)?;
        transaction.commit().map_err(db_error)?;
        self.get_session(workspace_id, id)
    }

    /// Closes the database before its workspace lock is released.
    pub fn close(self) -> Result<(), Error> {
        self.connection
            .close()
            .map_err(|(_, error)| db_error(error))
    }
}

type StoredSession = (String, String, String, String, String, i64);

fn session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredSession> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

fn decode_session(workspace_id: WorkspaceId, row: StoredSession) -> Result<Session, Error> {
    let (id, project_id, agent_id, created_at, updated_at, revision) = row;
    let invalid = || {
        Error::new(
            ErrorCode::InvalidConfig,
            "workspace.sqlite has invalid session metadata",
        )
    };
    if revision < 0 {
        return Err(invalid());
    }
    Ok(Session {
        workspace_id,
        id: id.parse().map_err(|_| invalid())?,
        project_id: project_id.parse().map_err(|_| invalid())?,
        agent_id: agent_id.parse().map_err(|_| invalid())?,
        created_at,
        updated_at,
        revision,
    })
}

fn db_error(error: rusqlite::Error) -> Error {
    Error::new(
        ErrorCode::InvalidConfig,
        format!("workspace.sqlite: {error}"),
    )
}

fn io_error(error: std::io::Error) -> Error {
    Error::new(
        ErrorCode::InvalidConfig,
        format!("workspace.sqlite: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn creates_private_database_with_matching_identity() {
        let root =
            std::env::temp_dir().join(format!("ethos-workspace-db-{}", WorkspaceId::generate()));
        fs::create_dir(&root).unwrap();
        let path = root.join("workspace.sqlite");
        let id = WorkspaceId::generate();
        WorkspaceDatabase::create(&path, id)
            .unwrap()
            .close()
            .unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(WorkspaceDatabase::open(&path, id).is_ok());
        assert!(WorkspaceDatabase::open(&path, WorkspaceId::generate()).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_missing_and_broken_database_without_creating_it() {
        let root =
            std::env::temp_dir().join(format!("ethos-workspace-db-{}", WorkspaceId::generate()));
        fs::create_dir(&root).unwrap();
        let path = root.join("workspace.sqlite");
        let id = WorkspaceId::generate();
        assert!(WorkspaceDatabase::open(&path, id).is_err());
        assert!(!path.exists());
        WorkspaceDatabase::create(&path, id)
            .unwrap()
            .close()
            .unwrap();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch("DROP TABLE session_events")
            .unwrap();
        drop(connection);
        assert!(WorkspaceDatabase::open(&path, id).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn schema_enforces_event_sequence_and_session_reference() {
        let root =
            std::env::temp_dir().join(format!("ethos-workspace-db-{}", WorkspaceId::generate()));
        fs::create_dir(&root).unwrap();
        let path = root.join("workspace.sqlite");
        let id = WorkspaceId::generate();
        let database = WorkspaceDatabase::create(&path, id).unwrap();
        let connection = &database.connection;
        let insert = "INSERT INTO session_events VALUES ('missing', 1, 'user', '{}', '2026-01-01T00:00:00Z')";
        assert!(connection.execute(insert, []).is_err());
        connection.execute(
            "INSERT INTO sessions VALUES ('session', 'default', 'agent', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0)",
            [],
        ).unwrap();
        let insert = "INSERT INTO session_events VALUES ('session', 1, 'user', '{}', '2026-01-01T00:00:00Z')";
        connection.execute(insert, []).unwrap();
        assert!(connection.execute(insert, []).is_err());
        database.close().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn session_pages_use_indexed_project_filter() {
        let root =
            std::env::temp_dir().join(format!("ethos-workspace-db-{}", WorkspaceId::generate()));
        fs::create_dir(&root).unwrap();
        let path = root.join("workspace.sqlite");
        let workspace_id = WorkspaceId::generate();
        let mut database = WorkspaceDatabase::create(&path, workspace_id).unwrap();
        let agent_id: AgentId = WorkspaceId::generate().to_string().parse().unwrap();
        let project_id: ProjectId = WorkspaceId::generate().to_string().parse().unwrap();
        for _ in 0..101 {
            database
                .create_session(workspace_id, ProjectId::Default, agent_id)
                .unwrap();
            database
                .create_session(workspace_id, project_id, agent_id)
                .unwrap();
        }

        let first = database.page_sessions(workspace_id, None, None).unwrap();
        assert_eq!(first.items.len(), 100);
        let second = database
            .page_sessions(workspace_id, None, first.next_cursor)
            .unwrap();
        assert_eq!(second.items.len(), 100);
        let third = database
            .page_sessions(workspace_id, None, second.next_cursor)
            .unwrap();
        assert_eq!(third.items.len(), 2);
        assert!(third.next_cursor.is_none());
        let ids: Vec<_> = first
            .items
            .iter()
            .chain(&second.items)
            .chain(&third.items)
            .map(|session| session.id)
            .collect();
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));

        let filtered = database
            .page_sessions(workspace_id, Some(project_id), None)
            .unwrap();
        assert_eq!(filtered.items.len(), 100);
        assert!(
            filtered
                .items
                .iter()
                .all(|session| session.project_id == project_id)
        );
        let remaining = database
            .page_sessions(workspace_id, Some(project_id), filtered.next_cursor)
            .unwrap();
        assert_eq!(remaining.items.len(), 1);
        assert!(remaining.next_cursor.is_none());
        let plan: String = database
            .connection
            .query_row(
                "EXPLAIN QUERY PLAN SELECT id FROM sessions WHERE project_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3",
                params![project_id.to_string(), "", 101],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("sessions_by_project_id"), "{plan}");
        database.close().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
