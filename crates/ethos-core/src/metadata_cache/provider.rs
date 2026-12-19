//! Automatic discovery records keyed by built-in provider and exact model name.
//! Provider metadata remains independent of the downloaded Models.dev catalogue.

use super::{read_cache, revision, write_cache};
use crate::{Error, ErrorCode, home::Home};
use model_provider::{
    metadata::ProviderMetadata,
    provider::{Provider, ProviderId, validate_base_url},
};
use serde::{Deserialize, Serialize};

const MAX_BYTES: usize = 16 * 1024 * 1024;

/// Immutable successful discovery. Failed refreshes leave this record untouched.
/// OpenAI model lookup supplies no context bounds, so only Ollama has records.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CachedProviderMetadata {
    version: u32,
    provider_id: ProviderId,
    source: String,
    fetched_at: u64,
    revision: String,
    metadata: ProviderMetadata,
}

fn invalid() -> Error {
    Error::new(ErrorCode::InvalidConfig, "invalid provider metadata cache")
}

fn filename(provider_id: ProviderId, model: &str) -> String {
    // Opaque model names never become path components.
    format!(
        "{}-{}.json",
        provider_id.as_str(),
        revision(model.as_bytes())
    )
}

impl CachedProviderMetadata {
    pub fn new(
        provider: &Provider,
        metadata: ProviderMetadata,
        fetched_at: u64,
    ) -> Result<Self, Error> {
        provider.validate().map_err(|_| invalid())?;
        let source = provider.url().map_err(|_| invalid())?.to_string();
        let mut cached = Self {
            version: 1,
            provider_id: provider.id(),
            source,
            fetched_at,
            revision: String::new(),
            metadata,
        };
        cached.revision = cached.content_revision()?;
        cached.validate()?;
        Ok(cached)
    }

    fn content_revision(&self) -> Result<String, Error> {
        let bytes = serde_json::to_vec(&(self.provider_id, &self.source, &self.metadata))
            .map_err(|_| invalid())?;
        if bytes.len() > MAX_BYTES - 4096 {
            return Err(invalid());
        }
        Ok(revision(&bytes))
    }

    fn validate(&self) -> Result<(), Error> {
        if self.version != 1
            || self.metadata.model.trim().is_empty()
            || [
                self.metadata.native_context_tokens,
                self.metadata.configured_context_tokens,
                self.metadata.observed_context_tokens,
            ]
            .contains(&Some(0))
            || self.content_revision()? != self.revision
        {
            return Err(invalid());
        }
        // The cache accepts the same safe URL shape as provider connections.
        // Cleartext transport policy is checked against current config on lookup.
        if validate_base_url(&self.source, true)
            .map_err(|_| invalid())?
            .as_str()
            != self.source
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }
    pub fn provider_id(&self) -> ProviderId {
        self.provider_id
    }
    pub fn source(&self) -> &str {
        &self.source
    }
    pub fn fetched_at(&self) -> u64 {
        self.fetched_at
    }
    pub fn revision(&self) -> &str {
        &self.revision
    }
}

/// Reads a successful discovery for this exact connection and model name.
/// A changed connection is a cache miss; malformed or unsafe storage is an error.
pub fn load(
    home: &Home,
    provider: &Provider,
    model: &str,
) -> Result<Option<CachedProviderMetadata>, Error> {
    provider.validate().map_err(|_| invalid())?;
    if provider.discovery().is_none() {
        return Ok(None);
    }
    let Some(bytes) = read_cache(home, &filename(provider.id(), model), MAX_BYTES)? else {
        return Ok(None);
    };
    let cache: CachedProviderMetadata = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    cache.validate()?;
    if cache.provider_id != provider.id() || cache.metadata.model != model {
        return Err(invalid());
    }
    if cache.source != provider.url().map_err(|_| invalid())?.as_str() {
        return Ok(None);
    }
    Ok(Some(cache))
}

/// Persist before publishing the new snapshot. Callers hold the instance lock.
pub fn save(home: &Home, cache: &CachedProviderMetadata) -> Result<(), Error> {
    cache.validate()?;
    write_cache(
        home,
        &filename(cache.provider_id, &cache.metadata.model),
        cache,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::Source;
    use model_provider::provider::OllamaProvider;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    fn home() -> Home {
        let home = Home {
            path: std::env::temp_dir()
                .join(format!("ethos-provider-cache-{}", uuid::Uuid::new_v4())),
            source: Source::Argument,
        };
        home.initialise().unwrap();
        home
    }

    fn metadata(model: &str, context: u64) -> ProviderMetadata {
        ProviderMetadata {
            model: model.into(),
            native_context_tokens: Some(131072),
            configured_context_tokens: Some(8192),
            observed_context_tokens: Some(context),
            capabilities: Some(vec!["completion".into()]),
        }
    }

    #[test]
    fn exact_models_and_connections_have_independent_immutable_records() {
        let home = home();
        let provider = OllamaProvider::default();
        let selected = Provider::Ollama(provider.clone());
        assert!(
            load(&home, &selected, "namespace/model:tag")
                .unwrap()
                .is_none()
        );
        let first = CachedProviderMetadata::new(
            &Provider::Ollama(provider.clone()),
            metadata("namespace/model:tag", 4096),
            100,
        )
        .unwrap();
        save(&home, &first).unwrap();
        let second = CachedProviderMetadata::new(
            &Provider::Ollama(provider.clone()),
            metadata("namespace/model:tag", 2048),
            200,
        )
        .unwrap();
        save(&home, &second).unwrap();
        let loaded = load(&home, &selected, "namespace/model:tag")
            .unwrap()
            .unwrap();
        assert_eq!(loaded.metadata().observed_context_tokens, Some(2048));
        assert_eq!(loaded.revision(), second.revision());
        assert_ne!(loaded.revision(), first.revision());
        assert_eq!(first.metadata().observed_context_tokens, Some(4096));
        assert_eq!(loaded.source(), "http://127.0.0.1:11434/v1");
        assert_eq!(loaded.fetched_at(), 200);
        let unchanged = CachedProviderMetadata::new(
            &Provider::Ollama(provider.clone()),
            metadata("namespace/model:tag", 2048),
            300,
        )
        .unwrap();
        assert_eq!(unchanged.revision(), second.revision());
        assert!(load(&home, &selected, "namespace/model").unwrap().is_none());
        assert!(
            load(
                &home,
                &Provider::OpenAi(Default::default()),
                "namespace/model:tag"
            )
            .unwrap()
            .is_none()
        );
        let another_connection = Provider::Ollama(OllamaProvider {
            base_url: "http://127.0.0.1:11435/v1".into(),
            ..Default::default()
        });
        assert!(
            load(&home, &another_connection, "namespace/model:tag")
                .unwrap()
                .is_none()
        );
        assert!(
            !home
                .path
                .join("cache/model-metadata/models.dev.json")
                .exists()
        );
        let path = home
            .path
            .join("cache/model-metadata")
            .join(filename(ProviderId::Ollama, "namespace/model:tag"));
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_dir_all(home.path).unwrap();
    }

    #[test]
    fn rejects_corruption_unsafe_paths_and_invalid_replacements() {
        let home = home();
        let provider = OllamaProvider::default();
        let selected = Provider::Ollama(provider.clone());
        let cache = CachedProviderMetadata::new(
            &Provider::Ollama(provider.clone()),
            metadata("../namespace/model:tag", 4096),
            100,
        )
        .unwrap();
        save(&home, &cache).unwrap();
        let path = home
            .path
            .join("cache/model-metadata")
            .join(filename(ProviderId::Ollama, "../namespace/model:tag"));
        let original = fs::read(&path).unwrap();
        let mut invalid = cache.clone();
        invalid.metadata.observed_context_tokens = Some(0);
        assert!(save(&home, &invalid).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        for (field, value) in [
            ("version", serde_json::json!(2)),
            ("provider_id", serde_json::json!("openai")),
            ("revision", serde_json::json!("secret")),
            ("source", serde_json::json!("https://user:secret@host/v1")),
        ] {
            let mut candidate = serde_json::to_value(&cache).unwrap();
            candidate[field] = value;
            fs::write(&path, serde_json::to_vec(&candidate).unwrap()).unwrap();
            assert!(
                !load(&home, &selected, "../namespace/model:tag")
                    .err()
                    .unwrap()
                    .message
                    .contains("secret")
            );
        }
        fs::write(&path, &original).unwrap();
        let target = path.with_extension("saved");
        fs::rename(&path, &target).unwrap();
        symlink(&target, &path).unwrap();
        assert!(load(&home, &selected, "../namespace/model:tag").is_err());
        assert!(save(&home, &cache).is_err());
        assert_eq!(fs::read(&target).unwrap(), original);
        fs::remove_file(&path).unwrap();
        fs::rename(&target, &path).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_BYTES as u64 + 1)
            .unwrap();
        assert!(load(&home, &selected, "../namespace/model:tag").is_err());
        fs::remove_dir_all(home.path).unwrap();
    }
}
