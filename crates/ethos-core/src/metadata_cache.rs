//! Instance-owned metadata persistence under the instance lock.
//! Run this filesystem work on blocking workers, outside synchronous lifecycle hooks.

use crate::{
    Error, ErrorCode,
    home::{Home, validate_private_path},
};
use model_provider::metadata::{
    MAX_DOCUMENT_BYTES, MODELS_DEV_LICENCE, Metadata,
    download::{MAX_ETAG_BYTES, SOURCE},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
};

pub mod provider;

// A JSON string can encode one document byte as six bytes (a Unicode escape).
const MAX_CACHE_BYTES: usize = MAX_DOCUMENT_BYTES * 6 + 16 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u32,
    source: String,
    etag: Option<String>,
    fetched_at: u64,
    validated_at: u64,
    revision: String,
    document: String,
    licence: String,
}

/// Validated raw data and its normalised snapshot. Shared readers cannot mutate it.
#[derive(Clone)]
pub struct CachedMetadata {
    envelope: Envelope,
    metadata: Metadata,
}

fn invalid() -> Error {
    Error::new(ErrorCode::InvalidConfig, "invalid model metadata cache")
}

fn storage_error(_: std::io::Error) -> Error {
    Error::new(
        ErrorCode::Unavailable,
        "model metadata cache storage operation failed",
    )
}

fn revision(document: &[u8]) -> String {
    Sha256::digest(document)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl CachedMetadata {
    pub fn new(document: Vec<u8>, etag: Option<String>, fetched_at: u64) -> Result<Self, Error> {
        if document.len() > MAX_DOCUMENT_BYTES {
            return Err(invalid());
        }
        let revision = revision(&document);
        Self::validate(Envelope {
            version: 1,
            source: SOURCE.to_owned(),
            etag,
            fetched_at,
            validated_at: fetched_at,
            revision,
            document: String::from_utf8(document).map_err(|_| invalid())?,
            licence: MODELS_DEV_LICENCE.to_owned(),
        })
    }

    fn validate(envelope: Envelope) -> Result<Self, Error> {
        if envelope.version != 1
            || envelope.source != SOURCE
            || envelope.licence != MODELS_DEV_LICENCE
            || envelope.validated_at < envelope.fetched_at
            || envelope.document.len() > MAX_DOCUMENT_BYTES
            || envelope.etag.as_ref().is_some_and(|etag| {
                etag.is_empty()
                    || etag.len() > MAX_ETAG_BYTES
                    || !etag.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
            })
            || revision(envelope.document.as_bytes()) != envelope.revision
        {
            return Err(invalid());
        }
        let metadata = Metadata::parse(envelope.document.as_bytes()).map_err(|_| invalid())?;
        Ok(Self { envelope, metadata })
    }

    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }
    pub fn revision(&self) -> &str {
        &self.envelope.revision
    }
    pub fn etag(&self) -> Option<&str> {
        self.envelope.etag.as_deref()
    }
    /// Unix seconds when this document was downloaded.
    pub fn fetched_at(&self) -> u64 {
        self.envelope.fetched_at
    }
    /// Unix seconds when upstream last confirmed this document (200 or 304).
    pub fn validated_at(&self) -> u64 {
        self.envelope.validated_at
    }

    /// A 304 advances the observation while preserving content and its revision.
    /// Persist the returned value before publishing it to new readers.
    pub fn revalidated(&self, at: u64) -> Result<Self, Error> {
        if at < self.envelope.validated_at {
            return Err(invalid());
        }
        let mut next = self.clone();
        next.envelope.validated_at = at;
        Ok(next)
    }
}

fn cache_path(home: &Home, name: &str, create: bool) -> Result<Option<PathBuf>, Error> {
    validate_private_path(&home.path, false)?;
    for directory in [
        home.path.join("cache"),
        home.path.join("cache/model-metadata"),
    ] {
        match fs::symlink_metadata(&directory) {
            Ok(_) => validate_private_path(&directory, false)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
                match fs::DirBuilder::new().mode(0o700).create(&directory) {
                    Ok(()) => (),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(storage_error(error)),
                }
                validate_private_path(&directory, false)?;
            }
            Err(error) => return Err(storage_error(error)),
        }
        if create {
            // Another record writer may have just created these directories.
            // Sync their parent entries before acknowledging any durable record.
            File::open(&directory)
                .and_then(|file| file.sync_all())
                .map_err(storage_error)?;
            File::open(directory.parent().unwrap())
                .and_then(|file| file.sync_all())
                .map_err(storage_error)?;
        }
    }
    Ok(Some(home.path.join("cache/model-metadata").join(name)))
}

/// Missing storage is distinct from unsafe paths or an invalid cache.
/// The service reports errors and falls back to an empty snapshot when needed.
pub fn load(home: &Home) -> Result<Option<CachedMetadata>, Error> {
    let Some(bytes) = read_cache(home, "models.dev.json", MAX_CACHE_BYTES)? else {
        return Ok(None);
    };
    let envelope = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    CachedMetadata::validate(envelope).map(Some)
}

fn read_cache(home: &Home, name: &str, max_bytes: usize) -> Result<Option<Vec<u8>>, Error> {
    let Some(path) = cache_path(home, name, false)? else {
        return Ok(None);
    };
    match fs::symlink_metadata(&path) {
        Ok(_) => validate_private_path(&path, true)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(storage_error(error)),
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(storage_error)?;
    if file.metadata().map_err(storage_error)?.len() > max_bytes as u64 {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(storage_error)?;
    if bytes.len() > max_bytes {
        return Err(invalid());
    }
    Ok(Some(bytes))
}

/// Atomically replaces the whole envelope, including its document and validator.
/// The service publishes a new active snapshot only after this succeeds.
pub fn save(home: &Home, cache: &CachedMetadata) -> Result<(), Error> {
    write_cache(home, "models.dev.json", &cache.envelope)
}

fn write_cache(home: &Home, name: &str, envelope: &impl Serialize) -> Result<(), Error> {
    let path = cache_path(home, name, true)?.unwrap();
    match fs::symlink_metadata(&path) {
        Ok(_) => validate_private_path(&path, true)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(storage_error(error)),
    }
    let parent = path.parent().unwrap();
    let temporary = parent.join(format!(".metadata-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary)
            .map_err(storage_error)?;
        let mut file = BufWriter::new(file);
        serde_json::to_writer(&mut file, envelope)
            .map_err(|_| Error::new(ErrorCode::Unavailable, "model metadata cache write failed"))?;
        file.flush().map_err(storage_error)?;
        file.get_ref().sync_all().map_err(storage_error)?;
        if fs::symlink_metadata(&path).is_ok() {
            validate_private_path(&path, true)?;
        }
        fs::rename(&temporary, &path).map_err(storage_error)?;
        File::open(parent)
            .and_then(|file| file.sync_all())
            .map_err(storage_error)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::Source;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const DOCUMENT: &[u8] =
        br#"{"openai":{"id":"openai","models":{"example":{"id":"example","type":"chat","limit":{"input":128000},"api":{"chat-completions":{}}}}}}"#;

    fn home() -> Home {
        let home = Home {
            path: std::env::temp_dir().join(format!("ethos-metadata-{}", uuid::Uuid::new_v4())),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        home
    }

    #[test]
    fn persists_complete_envelopes_and_preserves_older_snapshots() {
        let home = home();
        let _lock = home.lock().unwrap();
        assert!(load(&home).unwrap().is_none());
        assert!(!home.path.join("cache").exists());
        let legacy = serde_json::json!({"etag": "\"legacy\""});
        write_cache(&home, "litellm.json", &legacy).unwrap();
        assert!(load(&home).unwrap().is_none());
        let first = CachedMetadata::new(DOCUMENT.to_vec(), Some("W/\"one\"".into()), 100).unwrap();
        save(&home, &first).unwrap();
        let path = cache_path(&home, "models.dev.json", false)
            .unwrap()
            .unwrap();
        let stored: Envelope = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored.document.as_bytes(), DOCUMENT);
        assert_eq!(stored.source, SOURCE);
        assert_eq!(stored.licence, MODELS_DEV_LICENCE);
        let loaded = load(&home).unwrap().unwrap();
        assert_eq!(loaded.revision(), first.revision());
        assert_eq!(loaded.etag(), Some("W/\"one\""));
        assert!(loaded.metadata().find("openai", "example").is_some());

        let checked = loaded.revalidated(200).unwrap();
        save(&home, &checked).unwrap();
        let loaded = load(&home).unwrap().unwrap();
        assert_eq!(loaded.revision(), first.revision());
        assert_eq!(loaded.fetched_at(), 100);
        assert_eq!(loaded.validated_at(), 200);
        assert_eq!(first.validated_at(), 100);
        assert!(loaded.revalidated(199).is_err());

        let mut changed = DOCUMENT.to_vec();
        changed.push(b'\n');
        let next = CachedMetadata::new(changed, None, 300).unwrap();
        save(&home, &next).unwrap();
        let loaded = load(&home).unwrap().unwrap();
        assert_eq!(loaded.revision(), next.revision());
        assert_ne!(loaded.revision(), first.revision());
        assert_eq!(loaded.etag(), None);
        for (name, mode) in [
            ("cache", 0o700),
            ("cache/model-metadata", 0o700),
            ("cache/model-metadata/models.dev.json", 0o600),
        ] {
            assert_eq!(
                fs::metadata(home.path.join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                mode
            );
        }
        let legacy_path = path.with_file_name("litellm.json");
        let unchanged: serde_json::Value =
            serde_json::from_slice(&fs::read(legacy_path).unwrap()).unwrap();
        assert_eq!(unchanged, legacy);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
        fs::remove_dir_all(&home.path).unwrap();
    }

    #[test]
    fn rejects_corrupt_envelopes_and_invalid_documents_without_echoing_data() {
        let home = home();
        let cache = CachedMetadata::new(DOCUMENT.to_vec(), None, 100).unwrap();
        save(&home, &cache).unwrap();
        let path = cache_path(&home, "models.dev.json", false)
            .unwrap()
            .unwrap();
        let original = serde_json::to_value(&cache.envelope).unwrap();
        for (field, value) in [
            ("version", serde_json::json!(2)),
            ("source", serde_json::json!("https://secret.example")),
            ("revision", serde_json::json!("secret")),
            ("etag", serde_json::json!("secret\r\n")),
            ("etag", serde_json::json!("x".repeat(MAX_ETAG_BYTES + 1))),
            ("validated_at", serde_json::json!(99)),
            ("licence", serde_json::json!("secret")),
            ("document", serde_json::json!("{}")),
        ] {
            let mut candidate = original.clone();
            candidate[field] = value;
            fs::write(&path, serde_json::to_vec(&candidate).unwrap()).unwrap();
            let error = load(&home).err().unwrap();
            assert_eq!(error.code, ErrorCode::InvalidConfig, "{field}");
            assert!(!error.message.contains("secret"));
        }
        let mut invalid = cache.envelope.clone();
        invalid.document = "{}".into();
        invalid.revision = revision(invalid.document.as_bytes());
        fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
        assert!(load(&home).is_err());
        fs::write(&path, b"{broken secret").unwrap();
        assert!(load(&home).is_err());
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_CACHE_BYTES as u64 + 1)
            .unwrap();
        assert!(load(&home).is_err());
        assert!(CachedMetadata::new(b"{}".to_vec(), None, 100).is_err());
        fs::remove_dir_all(&home.path).unwrap();
    }

    #[test]
    fn rejects_unsafe_paths_and_failed_replacement_preserves_existing_cache() {
        let home = home();
        let cache = CachedMetadata::new(DOCUMENT.to_vec(), None, 100).unwrap();
        save(&home, &cache).unwrap();
        let path = cache_path(&home, "models.dev.json", false)
            .unwrap()
            .unwrap();
        let original = fs::read(&path).unwrap();
        let backup = path.with_extension("saved");
        fs::rename(&path, &backup).unwrap();
        symlink(&backup, &path).unwrap();
        assert!(load(&home).is_err());
        assert!(save(&home, &cache.revalidated(200).unwrap()).is_err());
        assert_eq!(fs::read(&backup).unwrap(), original);
        fs::remove_file(&path).unwrap();
        fs::rename(&backup, &path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&home).is_err());
        assert!(save(&home, &cache).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(load(&home).unwrap().unwrap().validated_at(), 100);
        let directory = home.path.join("cache/model-metadata");
        let saved = home.path.join("saved-cache");
        fs::rename(&directory, &saved).unwrap();
        symlink(&saved, &directory).unwrap();
        assert!(load(&home).is_err());
        assert!(save(&home, &cache).is_err());
        fs::remove_file(&directory).unwrap();
        fs::rename(&saved, &directory).unwrap();
        assert_eq!(fs::read(&path).unwrap(), original);
        fs::remove_dir_all(&home.path).unwrap();
    }
}
