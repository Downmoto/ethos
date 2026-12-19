//! Private provider keys owned by the instance. Callers hold the instance lock.

use crate::{
    Error, ErrorCode,
    home::{Home, validate_private_path},
};
use model_provider::provider::{CredentialRequirement, Provider};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub const MAX_BYTES: usize = 16 * 1024;

/// An admitted turn retains its own credential snapshot across rotation/removal.
/// Deliberately omits Debug to prevent accidental logging.
#[derive(Clone)]
pub struct Credential(Vec<u8>);

impl Credential {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// Captures a provider's credential while the caller owns the instance.
pub fn for_provider(home: &Home, provider: &Provider) -> Result<Option<Credential>, Error> {
    capture(home, provider, provider.generation_credential())
}

pub fn for_discovery(home: &Home, provider: &Provider) -> Result<Option<Credential>, Error> {
    let Some(discovery) = provider.discovery() else {
        return Ok(None);
    };
    capture(home, provider, discovery.credential_requirement())
}

fn capture(
    home: &Home,
    provider: &Provider,
    requirement: CredentialRequirement,
) -> Result<Option<Credential>, Error> {
    provider
        .validate()
        .map_err(|error| Error::new(ErrorCode::InvalidConfig, error.message))?;
    let key = read(home, provider.id().as_str())?;
    if key.is_none() && requirement == CredentialRequirement::Required {
        return Err(Error::new(
            ErrorCode::ProviderCredentialMissing,
            format!(
                "provider credential missing; set it with ethos provider credential set {} <token>",
                provider.id().as_str()
            ),
        ));
    }
    Ok(key)
}

fn storage_error(_: std::io::Error) -> Error {
    Error::new(
        ErrorCode::Unavailable,
        "provider credential storage operation failed",
    )
}

fn check_path(path: &Path, file: bool) -> Result<(), Error> {
    validate_private_path(path, file)?;
    let mode = fs::symlink_metadata(path).map_err(storage_error)?.mode() & 0o777;
    if mode != if file { 0o600 } else { 0o700 } {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "provider secrets require mode 0600 for files and 0700 for directories",
        ));
    }
    Ok(())
}

fn sync(path: &Path) -> Result<(), Error> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(storage_error)
}

fn key_path(home: &Home, id: &str, create: bool) -> Result<Option<PathBuf>, Error> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(Error::new(
            ErrorCode::InvalidRequest,
            "invalid provider credential path component",
        ));
    }
    validate_private_path(&home.path, false)?;
    for directory in [
        home.path.join("secrets"),
        home.path.join("secrets/providers"),
    ] {
        match fs::symlink_metadata(&directory) {
            Ok(_) => check_path(&directory, false)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&directory)
                    .map_err(storage_error)?;
                check_path(&directory, false)?;
                sync(&directory)?;
                sync(directory.parent().unwrap())?;
            }
            Err(error) => return Err(storage_error(error)),
        }
    }
    Ok(Some(home.path.join("secrets/providers").join(id)))
}

fn exists(path: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            check_path(path, true)?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(storage_error(error)),
    }
}

fn validate_bytes(bytes: &[u8]) -> Result<(), Error> {
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return Err(Error::new(
            ErrorCode::InvalidRequest,
            "provider credential must contain 1 through 16384 bytes",
        ));
    }
    if !model_provider::provider::valid_bearer_token(bytes) {
        return Err(Error::new(
            ErrorCode::InvalidRequest,
            "provider credential must contain only printable ASCII without whitespace",
        ));
    }
    Ok(())
}

/// Reads an owned snapshot. Missing keys remain distinct from invalid storage.
pub fn read(home: &Home, id: &str) -> Result<Option<Credential>, Error> {
    let Some(path) = key_path(home, id, false)? else {
        return Ok(None);
    };
    if !exists(&path)? {
        return Ok(None);
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(storage_error)?;
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(storage_error)?;
    validate_bytes(&bytes)
        .map_err(|error| Error::new(ErrorCode::ProviderCredentialInvalid, error.message))?;
    Ok(Some(Credential(bytes)))
}

/// Atomically replaces one key while the daemon or stopped CLI owns the instance.
pub fn set(home: &Home, id: &str, bytes: &[u8]) -> Result<(), Error> {
    validate_bytes(bytes)?;
    let path = key_path(home, id, true)?.unwrap();
    exists(&path)?;
    let parent = path.parent().unwrap();
    let temporary = parent.join(format!(".credential-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary)
            .map_err(storage_error)?;
        file.write_all(bytes).map_err(storage_error)?;
        file.sync_all().map_err(storage_error)?;
        exists(&path)?;
        fs::rename(&temporary, &path).map_err(storage_error)?;
        sync(parent).map_err(|_| {
            Error::new(
                ErrorCode::Unavailable,
                "provider credential was replaced, but durability could not be confirmed",
            )
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

/// Removes one key idempotently while the caller owns the instance.
pub fn remove(home: &Home, id: &str) -> Result<(), Error> {
    let Some(path) = key_path(home, id, false)? else {
        return Ok(());
    };
    if exists(&path)? {
        fs::remove_file(&path).map_err(storage_error)?;
        sync(path.parent().unwrap()).map_err(|_| {
            Error::new(
                ErrorCode::Unavailable,
                "provider credential was removed, but durability could not be confirmed",
            )
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{self, ProviderId},
        home::Source,
    };
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn replacement_and_removal_preserve_admitted_snapshots() {
        let home = Home {
            path: std::env::temp_dir().join(format!("ethos-secret-{}", uuid::Uuid::new_v4())),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        let _lock = home.lock().unwrap();
        assert!(read(&home, "primary").unwrap().is_none());
        set(&home, "primary", b"first-secret").unwrap();
        let snapshot = read(&home, "primary").unwrap().unwrap();
        for invalid in [b"invalid key".as_slice(), b"invalid-key\n", b"invalid-\xff"] {
            assert_eq!(
                set(&home, "primary", invalid).unwrap_err().code,
                ErrorCode::InvalidRequest
            );
            assert_eq!(
                read(&home, "primary").unwrap().unwrap().as_bytes(),
                b"first-secret"
            );
        }
        set(&home, "primary", b"second-secret").unwrap();
        assert_eq!(snapshot.as_bytes(), b"first-secret");
        assert_eq!(
            read(&home, "primary").unwrap().unwrap().as_bytes(),
            b"second-secret"
        );
        for (name, mode) in [
            ("secrets", 0o700),
            ("secrets/providers", 0o700),
            ("secrets/providers/primary", 0o600),
        ] {
            assert_eq!(
                fs::metadata(home.path.join(name)).unwrap().mode() & 0o777,
                mode
            );
        }
        assert!(set(&home, "../escape", b"secret").is_err());
        assert!(set(&home, "primary", b"").is_err());
        assert!(set(&home, "primary", &vec![0; MAX_BYTES + 1]).is_err());
        let target = home.path.join("secrets/providers/primary");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read(&home, "primary").is_err());
        assert!(set(&home, "primary", b"secret").is_err());
        assert!(remove(&home, "primary").is_err());
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, home.path.join("secrets/providers/link")).unwrap();
        assert!(set(&home, "link", b"secret").is_err());
        assert!(read(&home, "link").is_err());
        assert!(remove(&home, "link").is_err());
        remove(&home, "primary").unwrap();
        remove(&home, "primary").unwrap();
        assert!(read(&home, "primary").unwrap().is_none());
        assert_eq!(snapshot.as_bytes(), b"first-secret");
        let providers = home.path.join("secrets/providers");
        let saved = home.path.join("secrets/saved-providers");
        fs::rename(&providers, &saved).unwrap();
        symlink(&saved, &providers).unwrap();
        assert!(set(&home, "primary", b"secret").is_err());
        assert!(read(&home, "primary").is_err());
        assert!(remove(&home, "primary").is_err());
        fs::remove_dir_all(home.path).unwrap();
    }

    #[test]
    fn built_in_credentials_are_required_or_optional_and_snapshotted() {
        let home = Home {
            path: std::env::temp_dir().join(format!("ethos-profile-key-{}", uuid::Uuid::new_v4())),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        let _lock = home.lock().unwrap();
        let config: config::Config = toml::from_str("schema_version=1").unwrap();
        let provider = config.provider(ProviderId::OpenAi);
        assert_eq!(
            for_provider(&home, &provider).err().unwrap().code,
            ErrorCode::ProviderCredentialMissing
        );
        set(&home, "other", b"other-private-key").unwrap();
        assert_eq!(
            for_provider(&home, &provider).err().unwrap().code,
            ErrorCode::ProviderCredentialMissing
        );
        set(&home, "openai", b"first-private-key").unwrap();
        assert!(for_discovery(&home, &provider).unwrap().is_none());
        let active = for_provider(&home, &provider).unwrap().unwrap();
        set(&home, "openai", b"second-private-key").unwrap();
        assert_eq!(
            for_provider(&home, &provider).unwrap().unwrap().as_bytes(),
            b"second-private-key"
        );
        remove(&home, "openai").unwrap();
        assert_eq!(
            for_provider(&home, &provider).err().unwrap().code.as_str(),
            "provider_credential_missing"
        );
        assert_eq!(active.as_bytes(), b"first-private-key");
        set(&home, "openai", b"restored-private-key").unwrap();
        assert_eq!(
            for_provider(&home, &provider).unwrap().unwrap().as_bytes(),
            b"restored-private-key"
        );
        let provider = config.provider(ProviderId::Ollama);
        assert!(for_provider(&home, &provider).unwrap().is_none());
        assert!(for_discovery(&home, &provider).unwrap().is_none());
        set(&home, "ollama", b"optional-private-key").unwrap();
        assert_eq!(
            for_discovery(&home, &provider).unwrap().unwrap().as_bytes(),
            b"optional-private-key"
        );
        assert_eq!(
            for_provider(&home, &provider).unwrap().unwrap().as_bytes(),
            b"optional-private-key"
        );
        fs::remove_dir_all(home.path).unwrap();
    }
}
