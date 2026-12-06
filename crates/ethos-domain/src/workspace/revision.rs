//! Revisions and atomic replacement for owner-edited definition files.

use super::file_ops::sync_directory;
use ethos_core::{Error, ErrorCode, home::validate_private_path};
use sha2::{Digest, Sha256};
use std::str::FromStr;
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, path::Path};
use uuid::Uuid;

/// SHA-256 digest of the exact file bytes used for compare-and-replace writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileRevision([u8; 32]);

impl FileRevision {
    /// Computes a revision from bytes, including whitespace and TOML comments.
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }
}

impl std::fmt::Display for FileRevision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for FileRevision {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() != 64
            || !text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "invalid file revision",
            ));
        }
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
                .map_err(|_| Error::new(ErrorCode::InvalidRequest, "invalid file revision"))?;
        }
        Ok(Self(bytes))
    }
}

/// Reads the current bytes after checking private ownership and file type.
pub(super) fn read_definition_file(definition_path: &Path) -> Result<Vec<u8>, Error> {
    validate_private_path(definition_path, true)?;
    fs::read(definition_path).map_err(io_error)
}

/// Re-reads, compares, and atomically replaces a file under its workspace lock.
pub(super) fn replace_definition_file(
    definition_path: &Path,
    expected_revision: FileRevision,
    replacement_bytes: &[u8],
) -> Result<FileRevision, Error> {
    let current_bytes = read_definition_file(definition_path)?;
    if FileRevision::of(&current_bytes) != expected_revision {
        return Err(Error::new(
            ErrorCode::StaleRevision,
            "file revision has changed",
        ));
    }
    let parent_directory = definition_path
        .parent()
        .ok_or_else(|| Error::new(ErrorCode::InvalidRequest, "file has no parent"))?;
    let temporary_path = parent_directory.join(format!(".replacing-{}", Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary_path)
        .map_err(io_error)?;
    file.write_all(replacement_bytes).map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    fs::rename(&temporary_path, definition_path).map_err(io_error)?;
    sync_directory(parent_directory)?;
    Ok(FileRevision::of(replacement_bytes))
}

fn io_error(error: std::io::Error) -> Error {
    Error::new(
        ErrorCode::InvalidConfig,
        format!("definition file: {error}"),
    )
}
