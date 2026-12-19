//! Workspace-local SQLite schema and identity checks.

use super::{
    WorkspaceId,
    agent::{AgentDefinition, AgentId},
    project::ProjectId,
    session::{Session, SessionId, SessionPage},
    turn::{TextEvent, TurnAdmission, TurnId},
};
use ethos_core::{Error, ErrorCode, config::Provider};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

mod history;
mod inspection;
mod ledger;
mod lifecycle;
mod summaries;
mod turns;
mod usage;

const CONTEXT_SCHEMA: &str = concat!(
    include_str!("database/summaries.sql"),
    include_str!("database/assemblies.sql"),
    include_str!("database/history.sql"),
);

const SCHEMA_VERSION: i64 = 2;
const SESSION_PAGE_SIZE: usize = 100;

/// An open workspace database tied to one verified workspace identity.
pub struct WorkspaceDatabase {
    connection: Connection,
}

impl WorkspaceDatabase {
    /// Creates version-2 schema in a new file inside an unpublished workspace.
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
        tx.execute_batch(include_str!("schema.sql"))
            .map_err(db_error)?;
        tx.execute_batch(CONTEXT_SCHEMA).map_err(db_error)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)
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
        // The schema version is fixed at creation. Check SQLite's documented
        // header before a writable connection could recover a legacy journal.
        let mut header = [0; 64];
        fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut header))
            .map_err(io_error)?;
        if &header[..16] != b"SQLite format 3\0" {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "workspace.sqlite has an invalid header",
            ));
        }
        check_schema_version(i64::from(i32::from_be_bytes(
            header[60..64].try_into().unwrap(),
        )))?;
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(db_error)?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(db_error)?;
        let version: i64 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(db_error)?;
        check_schema_version(version)?;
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
            "SELECT id, project_id, agent_id, created_at, updated_at, revision, active_turn_id FROM sessions LIMIT 0",
            "SELECT session_id, sequence, kind, payload_json, created_at, turn_id FROM session_events LIMIT 0",
            "SELECT id, session_id, idempotency_key, agent_id, agent_definition_json, agent_revision,
                    provider_id, model_name, connection_json, state, created_at, updated_at, terminal_cause
             FROM turns LIMIT 0",
            "SELECT id, project_id, session_id, turn_id, purpose, provider_id, model_name, api_surface,
                    state, started_at, ended_at, failure_code, finish_reason, metadata_revision,
                    metadata_source, price_json, input_tokens_estimate, output_tokens_estimate,
                    input_tokens, output_tokens, cached_input_tokens, reasoning_output_tokens,
                    estimated_cost_usd, cost_basis
             FROM model_requests LIMIT 0",
            "SELECT request_id, turn_id, sources_json, outbound_request_json, budget_json
             FROM context_snapshots LIMIT 0",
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
                "workspace.sqlite has broken record references",
            ));
        }
        // Earlier workspaces already use schema v2. Add the context tables
        // only after verifying identity, schema and integrity.
        connection.execute_batch(CONTEXT_SCHEMA).map_err(db_error)?;
        connection
            .prepare("SELECT request_id, assembled_request_json FROM context_assemblies LIMIT 0")
            .map_err(db_error)?;
        connection.prepare("SELECT request_id,session_id,first_turn,last_turn,first_sequence,last_sequence,
            text,prompt_revision,source_ids_json,parent_ids_json,before_tokens,after_tokens,superseded_by
            FROM context_summaries LIMIT 0").map_err(db_error)?;
        // Earlier v2 requests retain their original price and cost, with no inferred qualifiers.
        if !connection
            .column_exists(Some("main"), "model_requests", "pricing_qualifiers_json")
            .map_err(db_error)?
        {
            connection.execute_batch("ALTER TABLE model_requests ADD COLUMN pricing_qualifiers_json TEXT CHECK (json_valid(pricing_qualifiers_json))").map_err(db_error)?;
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

    pub(super) fn check_turn_admission(
        &self,
        session: SessionId,
        key: &str,
        text: &str,
    ) -> Result<Option<TurnId>, Error> {
        Self::check_admission(
            &self.connection,
            &session.to_string(),
            key,
            &encode_json(&TextEvent { text })?,
        )
    }

    fn check_admission(
        connection: &Connection,
        session_id: &str,
        idempotency_key: &str,
        input: &str,
    ) -> Result<Option<TurnId>, Error> {
        let existing = connection
            .query_row(
                "SELECT t.id, e.payload_json FROM turns t
             LEFT JOIN session_events e ON e.session_id = t.session_id AND e.turn_id = t.id
                  AND e.kind = 'user_input_original'
             WHERE t.session_id = ?1 AND t.idempotency_key = ?2",
                params![session_id, idempotency_key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()
            .map_err(db_error)?;
        if let Some((id, original)) = existing {
            let original = original.ok_or_else(|| {
                Error::new(
                    ErrorCode::InvalidConfig,
                    "turn is missing its original input",
                )
            })?;
            if original != input {
                return Err(Error::new(
                    ErrorCode::IdempotencyConflict,
                    "idempotency key already has a different input",
                ));
            }
            let id = id
                .parse()
                .map_err(|_| Error::new(ErrorCode::InvalidConfig, "invalid stored turn ID"))?;
            return Ok(Some(id));
        }
        let active: Option<String> = connection
            .query_row(
                "SELECT active_turn_id FROM sessions WHERE id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| Error::new(ErrorCode::NotFound, "session not found"))?;
        if active.is_some() {
            return Err(Error::new(
                ErrorCode::SessionBusy,
                "session already has an active turn",
            ));
        }
        Ok(None)
    }

    pub(super) fn admit_turn(
        &mut self,
        session: &Session,
        idempotency_key: &str,
        input: &str,
        agent: &AgentDefinition,
        provider: &Provider,
    ) -> Result<TurnAdmission, Error> {
        if idempotency_key.trim().is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "idempotency key must not be empty",
            ));
        }
        let input = encode_json(&TextEvent { text: input })?;
        let session_id = session.id.to_string();
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        if let Some(id) = Self::check_admission(&tx, &session_id, idempotency_key, &input)? {
            return Ok(TurnAdmission::Replay(id));
        }
        if agent.workspace_id != session.workspace_id || agent.id != session.agent_id {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "agent snapshot does not match the session",
            ));
        }
        let (provider_id, model) = agent.selected_model()?;
        agent.spec.validate()?;
        if provider_id != provider.id() {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "provider does not match the agent snapshot",
            ));
        }
        provider
            .validate()
            .map_err(|error| Error::new(ErrorCode::InvalidConfig, error.message))?;
        let id = TurnId::generate();
        let turn_id = id.to_string();
        tx.execute(
            "INSERT INTO turns (id, session_id, idempotency_key, agent_id, agent_definition_json,
                                agent_revision, provider_id, model_name, connection_json,
                                state, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'queued',
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![
                turn_id,
                session_id,
                idempotency_key,
                agent.id.to_string(),
                encode_json(&agent.spec)?,
                agent.revision.to_string(),
                provider_id.as_str(),
                model,
                encode_json(provider)?,
            ],
        )
        .map_err(db_error)?;
        tx.execute(
            "UPDATE sessions SET active_turn_id = ?1 WHERE id = ?2",
            params![turn_id, session_id],
        )
        .map_err(db_error)?;
        insert_event(
            &tx,
            &session_id,
            Some(&turn_id),
            "user_input_original",
            &input,
        )?;
        tx.commit().map_err(db_error)?;
        Ok(TurnAdmission::Created(id))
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
        serde_json::from_str::<serde_json::Value>(payload_json).map_err(|_| {
            Error::new(
                ErrorCode::InvalidRequest,
                "session event payload must be valid JSON",
            )
        })?;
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
        insert_event(&transaction, &id.to_string(), None, kind, payload_json)?;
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

fn check_schema_version(version: i64) -> Result<(), Error> {
    if version != SCHEMA_VERSION {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            format!("workspace.sqlite schema {version} is unsupported"),
        ));
    }
    Ok(())
}

fn encode_json(value: &impl serde::Serialize) -> Result<String, Error> {
    serde_json::to_string(value).map_err(|_| {
        Error::new(
            ErrorCode::InvalidRequest,
            "could not encode workspace record",
        )
    })
}

fn insert_event(
    tx: &Transaction<'_>,
    session_id: &str,
    turn_id: Option<&str>,
    kind: &str,
    payload_json: &str,
) -> Result<(), Error> {
    tx.execute(
        "INSERT INTO session_events (session_id, sequence, kind, payload_json, created_at, turn_id)
         SELECT ?1, COALESCE(MAX(sequence), 0) + 1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?4
         FROM session_events WHERE session_id = ?1",
        params![session_id, kind, payload_json, turn_id],
    ).map_err(db_error)?;
    tx.execute(
        "UPDATE sessions SET revision = revision + 1,
         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
        [session_id],
    )
    .map_err(db_error)?;
    Ok(())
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
        let insert = "INSERT INTO session_events (session_id, sequence, kind, payload_json, created_at) VALUES ('missing', 1, 'user', '{}', '2026-01-01T00:00:00Z')";
        assert!(connection.execute(insert, []).is_err());
        connection.execute(
            "INSERT INTO sessions (id, project_id, agent_id, created_at, updated_at, revision) VALUES ('session', 'default', 'agent', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0)",
            [],
        ).unwrap();
        let insert = "INSERT INTO session_events (session_id, sequence, kind, payload_json, created_at) VALUES ('session', 1, 'user', '{}', '2026-01-01T00:00:00Z')";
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
