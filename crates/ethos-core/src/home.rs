//! Resolves instance homes and checks ownership of managed paths.

use crate::{Error, ErrorCode, config, state};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Layer that selected the home path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Argument,
    Environment,
    Default,
}

impl Source {
    /// Returns the source label shown by the CLI.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Argument => "argument",
            Self::Environment => "environment",
            Self::Default => "default",
        }
    }
}

/// Resolved home path and its selection source.
pub struct Home {
    /// Canonical absolute home path, or a new path under a canonical parent.
    pub path: PathBuf,
    /// Layer that supplied the selected path.
    pub source: Source,
}

impl Home {
    /// Path to the owner-edited instance configuration.
    pub fn config_path(&self) -> PathBuf {
        self.path.join("config.toml")
    }

    /// Path to the lifecycle database.
    pub fn state_path(&self) -> PathBuf {
        self.path.join("state.sqlite")
    }

    /// Path to the private workspace registry directory.
    pub fn workspaces_path(&self) -> PathBuf {
        self.path.join("workspaces")
    }

    /// Path to the private local administration socket.
    pub fn control_path(&self) -> PathBuf {
        self.path.join("run/control.sock")
    }

    fn lock_path(&self) -> PathBuf {
        self.path.join("instance.lock")
    }

    fn run_path(&self) -> PathBuf {
        self.path.join("run")
    }

    /// Selects `--home`, then `ETHOS_HOME`, then `~/.ethos`.
    ///
    /// Existing homes are canonicalised. For a new home, its existing parent is
    /// canonicalised before appending the requested directory name.
    pub fn resolve(argument: Option<&Path>) -> Result<Self, Error> {
        let (chosen, source) = if let Some(path) = argument {
            (path.to_path_buf(), Source::Argument)
        } else if let Some(value) = std::env::var_os("ETHOS_HOME") {
            (PathBuf::from(value), Source::Environment)
        } else {
            (PathBuf::from("~/.ethos"), Source::Default)
        };
        let chosen = if chosen == Path::new("~") || chosen.starts_with("~/") {
            let user_home = std::env::var_os("HOME")
                .ok_or_else(|| Error::new(ErrorCode::InvalidRequest, "HOME is unset"))?;
            PathBuf::from(user_home).join(chosen.strip_prefix("~").unwrap())
        } else {
            chosen
        };
        let absolute = if chosen.is_absolute() {
            chosen
        } else {
            std::env::current_dir().map_err(io_error)?.join(chosen)
        };
        let path = if absolute.exists() {
            fs::canonicalize(&absolute).map_err(io_error)?
        } else {
            let parent = absolute
                .parent()
                .ok_or_else(|| Error::new(ErrorCode::InvalidRequest, "home has no parent"))?;
            let name = absolute
                .file_name()
                .ok_or_else(|| Error::new(ErrorCode::InvalidRequest, "home has no name"))?;
            fs::canonicalize(parent)
                .map_err(|e| {
                    Error::new(
                        ErrorCode::InvalidRequest,
                        format!("{}: {e}", parent.display()),
                    )
                })?
                .join(name)
        };
        Ok(Self { path, source })
    }

    /// Creates a private home once or validates an existing complete home.
    ///
    /// Partial homes are rejected without replacing their configuration or state.
    pub fn initialise(&self) -> Result<(), Error> {
        if self.path.exists() {
            validate_private_path(&self.path, false)?;
        } else {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&self.path)
                .map_err(io_error)?;
        }
        let lock = self.lock()?;
        let config_path = self.config_path();
        let state_path = self.state_path();
        let run_path = self.run_path();
        let has_config = config_path.symlink_metadata().is_ok();
        let has_state = state_path.symlink_metadata().is_ok();
        if has_config != has_state {
            let missing = if has_config {
                &state_path
            } else {
                &config_path
            };
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                format!(
                    "partial instance: {} is missing; repair it manually",
                    missing.display()
                ),
            ));
        }
        if has_config {
            validate_private_path(&config_path, true)?;
            validate_private_path(&state_path, true)?;
            config::load(&config_path)?;
            state::inspect(&state_path)?;
        }
        if run_path.symlink_metadata().is_ok() {
            validate_private_path(&run_path, false)?;
        } else if has_config {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                format!(
                    "partial instance: {} is missing; repair it manually",
                    run_path.display()
                ),
            ));
        } else {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&run_path)
                .map_err(io_error)?;
        }
        let workspaces_path = self.workspaces_path();
        if workspaces_path.symlink_metadata().is_ok() {
            validate_private_path(&workspaces_path, false)?;
        } else if has_config {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                format!(
                    "partial instance: {} is missing; initialise a fresh home",
                    workspaces_path.display()
                ),
            ));
        } else {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&workspaces_path)
                .map_err(io_error)?;
            File::open(&workspaces_path)
                .and_then(|dir| dir.sync_all())
                .map_err(io_error)?;
            File::open(&self.path)
                .and_then(|dir| dir.sync_all())
                .map_err(io_error)?;
        }
        if !has_config {
            write_config(&config_path)?;
            state::initialise(&state_path)?;
        }
        drop(lock);
        Ok(())
    }

    /// Holds exclusive ownership until the returned file handle is dropped.
    pub fn lock(&self) -> Result<File, Error> {
        let path = self.lock_path();
        if path.symlink_metadata().is_ok() {
            validate_private_path(&path, true)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(io_error)?;
        validate_private_path(&path, true)?;
        file.try_lock().map_err(|e| {
            let e: std::io::Error = e.into();
            if e.kind() == std::io::ErrorKind::WouldBlock {
                Error::new(
                    ErrorCode::InstanceBusy,
                    format!("{} is owned by another process", self.path.display()),
                )
            } else {
                io_error(e)
            }
        })?;
        Ok(file)
    }

    /// Checks managed paths for type, owner, and private permissions.
    pub fn validate(&self) -> Result<(), Error> {
        validate_private_path(&self.path, false)?;
        validate_private_path(&self.lock_path(), true)?;
        validate_private_path(&self.config_path(), true)?;
        validate_private_path(&self.state_path(), true)?;
        validate_private_path(&self.run_path(), false)?;
        let workspaces_path = self.workspaces_path();
        if let Err(error) = workspaces_path.symlink_metadata() {
            if error.kind() == std::io::ErrorKind::NotFound {
                return Err(Error::new(
                    ErrorCode::InvalidConfig,
                    format!(
                        "{} is missing; initialise a fresh 0.2.0 home",
                        workspaces_path.display()
                    ),
                ));
            }
            return Err(io_error(error));
        }
        validate_private_path(&workspaces_path, false)
    }
}

/// Rejects managed paths with an unsafe type, owner, or permission mode.
pub fn validate_private_path(path: &Path, expect_file: bool) -> Result<(), Error> {
    // Inspect the path itself so a symlink cannot pass by pointing at a private file.
    let meta = fs::symlink_metadata(path)
        .map_err(|e| Error::new(ErrorCode::InvalidConfig, format!("{}: {e}", path.display())))?;
    if meta.file_type().is_symlink()
        || (expect_file && !meta.is_file())
        || (!expect_file && !meta.is_dir())
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
    {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            format!(
                "{} has unsafe type, owner, or permissions; repair it manually",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn write_config(path: &Path) -> Result<(), Error> {
    // Sync the temporary file and parent directory around the rename so init
    // does not report a durable configuration before the directory entry is saved.
    let temp = path.with_file_name(format!(".config.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        use std::io::Write;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .map_err(io_error)?;
        file.write_all(config::INITIAL.as_bytes())
            .map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
        fs::rename(&temp, path).map_err(io_error)?;
        File::open(path.parent().unwrap())
            .map_err(io_error)?
            .sync_all()
            .map_err(io_error)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn io_error(e: std::io::Error) -> Error {
    Error::new(ErrorCode::InvalidConfig, e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture() -> PathBuf {
        std::env::temp_dir().join(format!("ethos-home-test-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn init_is_private_and_idempotent() {
        let path = fixture();
        let home = Home {
            path: path.clone(),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        let before = state::inspect(&path.join("state.sqlite")).unwrap();
        let config = fs::read(path.join("config.toml")).unwrap();
        home.initialise().unwrap();
        let after = state::inspect(&path.join("state.sqlite")).unwrap();
        assert_eq!(before.instance_id, after.instance_id);
        assert_eq!(after.run_generation, 0);
        assert_eq!(config, fs::read(path.join("config.toml")).unwrap());
        assert!(!path.join("run/control.sock").exists());
        for (name, mode) in [
            ("", 0o700),
            ("run", 0o700),
            ("workspaces", 0o700),
            ("config.toml", 0o600),
            ("state.sqlite", 0o600),
            ("instance.lock", 0o600),
        ] {
            assert_eq!(fs::metadata(path.join(name)).unwrap().mode() & 0o777, mode);
        }
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn partial_home_is_preserved() {
        let path = fixture();
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(path.join("config.toml"), config::INITIAL).unwrap();
        fs::set_permissions(path.join("config.toml"), fs::Permissions::from_mode(0o600)).unwrap();
        let home = Home {
            path: path.clone(),
            source: Source::Argument,
        };
        let error = home.initialise().unwrap_err();
        assert!(error.message.contains("state.sqlite"));
        assert_eq!(
            fs::read_to_string(path.join("config.toml")).unwrap(),
            config::INITIAL
        );
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn unsafe_path_is_rejected() {
        let path = fixture();
        let home = Home {
            path: path.clone(),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        fs::set_permissions(path.join("config.toml"), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            home.initialise().unwrap_err().code,
            ErrorCode::InvalidConfig
        );
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn ownership_is_exclusive_per_home() {
        let first_path = fixture();
        let second_path = fixture();
        let first = Home {
            path: first_path.clone(),
            source: Source::Argument,
        };
        let second = Home {
            path: second_path.clone(),
            source: Source::Argument,
        };
        first.initialise().unwrap();
        second.initialise().unwrap();
        let guard = first.lock().unwrap();
        assert_eq!(first.lock().unwrap_err().code, ErrorCode::InstanceBusy);
        assert!(second.lock().is_ok());
        drop(guard);
        assert!(first.lock().is_ok());
        fs::remove_dir_all(first_path).unwrap();
        fs::remove_dir_all(second_path).unwrap();
    }

    #[test]
    fn managed_directory_in_file_slot_is_rejected() {
        let path = fixture();
        let home = Home {
            path: path.clone(),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        fs::remove_file(path.join("config.toml")).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path.join("config.toml"))
            .unwrap();
        assert_eq!(
            home.initialise().unwrap_err().code,
            ErrorCode::InvalidConfig
        );
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn missing_workspace_registry_rejects_existing_home() {
        let path = fixture();
        let home = Home {
            path: path.clone(),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        let before = state::inspect(&home.state_path()).unwrap();
        fs::remove_dir(home.workspaces_path()).unwrap();
        let error = home.validate().unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidConfig);
        assert!(error.message.contains("fresh 0.2.0 home"));
        assert_eq!(
            home.initialise().unwrap_err().code,
            ErrorCode::InvalidConfig
        );
        let after = state::inspect(&home.state_path()).unwrap();
        assert_eq!(after.instance_id, before.instance_id);
        assert_eq!(after.run_generation, before.run_generation);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn old_database_is_rejected_without_replacement() {
        let path = fixture();
        let home = Home {
            path: path.clone(),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        let db = rusqlite::Connection::open(home.state_path()).unwrap();
        let instance_id: String = db
            .query_row("SELECT instance_id FROM instance_state", [], |row| {
                row.get(0)
            })
            .unwrap();
        db.execute_batch("DROP TABLE api_credential; PRAGMA user_version = 1")
            .unwrap();
        drop(db);
        fs::remove_dir(home.workspaces_path()).unwrap();
        let error = home.initialise().unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidConfig);
        assert!(error.message.contains("schema 1"));
        let db = rusqlite::Connection::open(home.state_path()).unwrap();
        let persisted_id: String = db
            .query_row("SELECT instance_id FROM instance_state", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(persisted_id, instance_id);
        drop(db);
        assert!(!home.workspaces_path().exists());
        fs::remove_dir_all(path).unwrap();
    }
}
