//! Durable instance identity and the clean shutdown marker.

use crate::{Error, ErrorCode};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Instant;

/// Last committed lifecycle values from the singleton database row.
#[derive(Debug)]
pub struct InstanceState {
    /// Identity retained across runs of the same home.
    pub instance_id: String,
    /// True when the prior run ended cleanly or the instance has never run.
    pub clean_shutdown: bool,
    /// Number of runs whose dirty startup marker was committed.
    pub run_generation: i64,
}

/// Creates schema version 2 and its initial clean singleton row.
pub fn initialise(path: &Path) -> Result<(), Error> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Error::new(ErrorCode::InvalidConfig, format!("{}: {e}", path.display())))?;
    drop(file);
    let mut db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(db_error)?;
    let tx = db.transaction().map_err(db_error)?;
    tx.execute_batch(
        "CREATE TABLE instance_state (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        instance_id TEXT NOT NULL,
        clean_shutdown INTEGER NOT NULL CHECK (clean_shutdown IN (0, 1)),
        run_generation INTEGER NOT NULL CHECK (run_generation >= 0)
    );
    CREATE TABLE api_credential (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        token_hash BLOB NOT NULL CHECK (length(token_hash) = 32)
    );
    PRAGMA user_version = 2;",
    )
    .map_err(db_error)?;
    tx.execute(
        "INSERT INTO instance_state VALUES (1, ?1, 1, 0)",
        params![uuid::Uuid::new_v4().to_string()],
    )
    .map_err(db_error)?;
    tx.commit().map_err(db_error)?;
    db.close().map_err(|(_, e)| db_error(e))?;
    fs::File::open(path.parent().unwrap())
        .and_then(|f| f.sync_all())
        .map_err(|e| Error::new(ErrorCode::InvalidConfig, e.to_string()))
}

/// Checks schema, integrity, and singleton cardinality before returning state.
pub fn inspect(path: &Path) -> Result<InstanceState, Error> {
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(db_error)?;
    let version = schema_version(&db)?;
    if version != 2 {
        return Err(unsupported_schema(version));
    }
    let integrity: String = db
        .pragma_query_value(None, "integrity_check", |row| row.get(0))
        .map_err(db_error)?;
    if integrity != "ok" {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            format!("state.sqlite integrity check: {integrity}"),
        ));
    }
    let row = db.query_row("SELECT instance_id, clean_shutdown, run_generation FROM instance_state WHERE singleton = 1", [], |r| {
        Ok(InstanceState { instance_id: r.get(0)?, clean_shutdown: r.get::<_, i64>(1)? == 1, run_generation: r.get(2)? })
    }).optional().map_err(db_error)?
        .ok_or_else(|| Error::new(ErrorCode::InvalidConfig, "state.sqlite is missing its instance row"))?;
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM instance_state", [], |r| r.get(0))
        .map_err(db_error)?;
    if count != 1 {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "state.sqlite has extra instance rows",
        ));
    }
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM api_credential", [], |r| r.get(0))
        .map_err(db_error)?;
    if count > 1 {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "state.sqlite has extra API credential rows",
        ));
    }
    let invalid: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM api_credential WHERE singleton != 1 OR typeof(token_hash) != 'blob' OR length(token_hash) != 32",
            [],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if invalid != 0 {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "state.sqlite has an invalid API credential",
        ));
    }
    Ok(row)
}

/// Loads the optional active API credential hash after validating instance state.
pub fn api_credential_hash(path: &Path) -> Result<Option<[u8; 32]>, Error> {
    inspect(path)?;
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(db_error)?;
    let stored: Option<Vec<u8>> = db
        .query_row(
            "SELECT token_hash FROM api_credential WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    stored
        .map(|bytes| {
            bytes.try_into().map_err(|_| {
                Error::new(
                    ErrorCode::InvalidConfig,
                    "state.sqlite has an invalid API credential",
                )
            })
        })
        .transpose()
}

/// Inserts the first credential hash in one transaction, refusing a duplicate.
pub fn create_api_credential(path: &Path, hash: &[u8; 32]) -> Result<(), Error> {
    write_api_credential(path, hash, CredentialChange::Create)
}

/// Replaces the active credential hash in one transaction.
pub fn rotate_api_credential(path: &Path, hash: &[u8; 32]) -> Result<(), Error> {
    write_api_credential(path, hash, CredentialChange::Rotate)
}

enum CredentialChange {
    Create,
    Rotate,
}

fn write_api_credential(
    path: &Path,
    hash: &[u8; 32],
    change: CredentialChange,
) -> Result<(), Error> {
    inspect(path)?;
    let mut db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(db_error)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let changed = match change {
        CredentialChange::Rotate => tx.execute(
            "UPDATE api_credential SET token_hash = ?1 WHERE singleton = 1",
            params![hash.as_slice()],
        ),
        CredentialChange::Create => tx.execute(
            "INSERT OR IGNORE INTO api_credential (singleton, token_hash) VALUES (1, ?1)",
            params![hash.as_slice()],
        ),
    }
    .map_err(db_error)?;
    if changed != 1 {
        return Err(match change {
            CredentialChange::Create => {
                Error::new(ErrorCode::InvalidRequest, "API credential already exists")
            }
            CredentialChange::Rotate => Error::new(
                ErrorCode::InvalidRequest,
                "API credential has not been created",
            ),
        });
    }
    tx.commit().map_err(db_error)
}

fn schema_version(db: &Connection) -> Result<i64, Error> {
    db.pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(db_error)
}

fn unsupported_schema(version: i64) -> Error {
    let action = if version < 2 {
        "initialise a fresh 0.2.0 home"
    } else {
        "use a compatible Ethos version"
    };
    Error::new(
        ErrorCode::InvalidConfig,
        format!("state.sqlite schema {version} is unsupported; {action}"),
    )
}

/// Commits the dirty marker and next generation, returning the prior row.
///
/// Callers use the prior `clean_shutdown` value to decide whether recovery is needed.
pub fn begin_run(path: &Path) -> Result<InstanceState, Error> {
    let prior = inspect(path)?;
    let mut db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(db_error)?;
    db.pragma_update(None, "foreign_keys", "ON")
        .map_err(db_error)?;
    let tx = db.transaction().map_err(db_error)?;
    let changed = tx.execute(
        "UPDATE instance_state SET clean_shutdown = 0, run_generation = run_generation + 1 WHERE singleton = 1",
        [],
    ).map_err(db_error)?;
    if changed != 1 {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "state.sqlite instance row changed during startup",
        ));
    }
    tx.commit().map_err(db_error)?;
    Ok(prior)
}

/// Marks a run clean before the shared shutdown deadline expires.
pub fn finish_run(path: &Path, deadline: Instant) -> Result<(), Error> {
    shutdown_remaining(deadline)?;
    let mut db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|error| shutdown_error_at(deadline, error))?;
    db.busy_timeout(sqlite_timeout(deadline)?)
        .map_err(shutdown_error)?;
    db.pragma_update(None, "foreign_keys", "ON")
        .map_err(|error| shutdown_error_at(deadline, error))?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| shutdown_error_at(deadline, error))?;
    let changed = tx
        .execute(
            "UPDATE instance_state SET clean_shutdown = 1 WHERE singleton = 1",
            [],
        )
        .map_err(|error| shutdown_error_at(deadline, error))?;
    if changed != 1 {
        return Err(Error::new(
            ErrorCode::CriticalFailure,
            "state.sqlite instance row missing during shutdown",
        ));
    }
    tx.busy_timeout(sqlite_timeout(deadline)?)
        .map_err(shutdown_error)?;
    tx.commit()
        .map_err(|error| shutdown_error_at(deadline, error))?;
    Ok(())
}

fn shutdown_remaining(deadline: Instant) -> Result<std::time::Duration, Error> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err(Error::new(
            ErrorCode::DeadlineExpired,
            "shutdown deadline expired",
        ))
    } else {
        Ok(remaining)
    }
}

fn sqlite_timeout(deadline: Instant) -> Result<std::time::Duration, Error> {
    // SQLite truncates durations to milliseconds, so allow one extra millisecond for a lock wait.
    Ok(shutdown_remaining(deadline)? + std::time::Duration::from_millis(1))
}

fn shutdown_error_at(deadline: Instant, error: rusqlite::Error) -> Error {
    if Instant::now() >= deadline {
        Error::new(ErrorCode::DeadlineExpired, "shutdown deadline expired")
    } else {
        shutdown_error(error)
    }
}

fn db_error(e: rusqlite::Error) -> Error {
    Error::new(ErrorCode::InvalidConfig, format!("state.sqlite: {e}"))
}

fn shutdown_error(e: rusqlite::Error) -> Error {
    Error::new(ErrorCode::CriticalFailure, format!("state.sqlite: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_tracks_dirty_and_clean_runs() {
        let path =
            std::env::temp_dir().join(format!("ethos-state-{}.sqlite", uuid::Uuid::new_v4()));
        initialise(&path).unwrap();
        let first = begin_run(&path).unwrap();
        assert!(first.clean_shutdown);
        assert_eq!(first.run_generation, 0);
        let dirty = inspect(&path).unwrap();
        assert!(!dirty.clean_shutdown);
        assert_eq!(dirty.run_generation, 1);
        let prior = begin_run(&path).unwrap();
        assert!(!prior.clean_shutdown);
        finish_run(&path, Instant::now() + std::time::Duration::from_secs(1)).unwrap();
        assert!(inspect(&path).unwrap().clean_shutdown);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn locked_clean_commit_expires_without_changing_marker() {
        let path =
            std::env::temp_dir().join(format!("ethos-state-{}.sqlite", uuid::Uuid::new_v4()));
        initialise(&path).unwrap();
        begin_run(&path).unwrap();
        let mut holder = Connection::open(&path).unwrap();
        let lock = holder
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let started = Instant::now();
        let error = finish_run(&path, started + std::time::Duration::from_millis(200)).unwrap_err();
        assert_eq!(error.code, ErrorCode::DeadlineExpired);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        drop(lock);
        assert!(!inspect(&path).unwrap().clean_shutdown);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn refuses_new_schema_and_missing_row() {
        let path =
            std::env::temp_dir().join(format!("ethos-state-{}.sqlite", uuid::Uuid::new_v4()));
        initialise(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA user_version = 3").unwrap();
        assert!(inspect(&path).is_err());
        db.execute_batch("PRAGMA user_version = 2; DELETE FROM instance_state")
            .unwrap();
        assert!(inspect(&path).is_err());
        drop(db);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_extra_rows_and_corrupt_database() {
        let path =
            std::env::temp_dir().join(format!("ethos-state-{}.sqlite", uuid::Uuid::new_v4()));
        initialise(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "DROP TABLE instance_state;
             CREATE TABLE instance_state (singleton INTEGER, instance_id TEXT, clean_shutdown INTEGER, run_generation INTEGER);
             INSERT INTO instance_state VALUES (1, 'one', 1, 0), (2, 'two', 1, 0);",
        )
        .unwrap();
        assert!(inspect(&path).is_err());
        drop(db);
        fs::remove_file(&path).unwrap();
        assert!(begin_run(&path).is_err());
        assert!(finish_run(&path, Instant::now() + std::time::Duration::from_secs(1)).is_err());
        assert!(!path.exists());

        fs::write(&path, b"not a SQLite database").unwrap();
        assert!(inspect(&path).is_err());
        assert!(begin_run(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"not a SQLite database");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn interrupted_transaction_keeps_previous_marker() {
        let path =
            std::env::temp_dir().join(format!("ethos-state-{}.sqlite", uuid::Uuid::new_v4()));
        initialise(&path).unwrap();
        let mut db = Connection::open(&path).unwrap();
        let tx = db.transaction().unwrap();
        tx.execute(
            "UPDATE instance_state SET clean_shutdown = 0, run_generation = 1",
            [],
        )
        .unwrap();
        drop(tx);
        let state = inspect(&path).unwrap();
        assert!(state.clean_shutdown);
        assert_eq!(state.run_generation, 0);
        drop(db);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn new_schema_has_empty_singleton_credential_table() {
        let path =
            std::env::temp_dir().join(format!("ethos-state-{}.sqlite", uuid::Uuid::new_v4()));
        initialise(&path).unwrap();
        assert!(inspect(&path).is_ok());
        let db = Connection::open(&path).unwrap();
        assert_eq!(schema_version(&db).unwrap(), 2);
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM api_credential", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        db.execute(
            "INSERT INTO api_credential VALUES (1, ?1)",
            params![vec![0_u8; 32]],
        )
        .unwrap();
        assert!(
            db.execute(
                "INSERT INTO api_credential VALUES (2, ?1)",
                params![vec![1_u8; 32]],
            )
            .is_err()
        );
        assert_eq!(schema_version(&db).unwrap(), 2);
        drop(db);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_old_and_broken_version_two_schema() {
        let path =
            std::env::temp_dir().join(format!("ethos-state-{}.sqlite", uuid::Uuid::new_v4()));
        initialise(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA user_version = 1").unwrap();
        assert!(inspect(&path).is_err());
        assert!(begin_run(&path).is_err());
        db.execute_batch("PRAGMA user_version = 2; DROP TABLE api_credential")
            .unwrap();
        assert!(inspect(&path).is_err());
        drop(db);
        fs::remove_file(path).unwrap();
    }
}
