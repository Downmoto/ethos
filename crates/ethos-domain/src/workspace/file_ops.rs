//! Private, durable file operations shared by workspace definitions.

use ethos_core::{Error, ErrorCode};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

pub(super) fn io_error(error: std::io::Error) -> Error {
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
