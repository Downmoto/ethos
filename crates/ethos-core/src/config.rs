//! Strict instance configuration and the sources of effective values.

use crate::{Error, ErrorCode};
pub use model_provider::provider::{
    OllamaProvider, OpenAiProvider, Provider, ProviderId, selected_model,
};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::Path;

/// Maximum shutdown grace, including for an active snapshot that differs from disk.
pub const MAX_GRACE_SECONDS: u16 = 600;

/// Configuration written when an instance home is first initialised.
pub const INITIAL: &str = "schema_version = 1\n\n[logging]\nlevel = \"info\"\n\n[shutdown]\ngrace_seconds = 30\n\n[api]\nlisten = \"127.0.0.1:8765\"\n";

/// Validated values for one instance configuration snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// On-disk schema version, currently fixed at 1.
    pub schema_version: u32,
    #[serde(default)]
    /// Restart-class logging configuration.
    pub logging: Logging,
    #[serde(default)]
    /// Live-reloadable shutdown grace period.
    pub shutdown: Shutdown,
    #[serde(default)]
    /// Restart-class local API listener configuration.
    pub api: Api,
    /// Optional restart-class connection settings for the built-in providers.
    #[serde(default)]
    pub openai: OpenAiProvider,
    #[serde(default)]
    pub ollama: OllamaProvider,
    #[serde(default)]
    pub are: Are,
}

impl Config {
    pub fn providers(&self) -> impl Iterator<Item = Provider> {
        [ProviderId::OpenAi, ProviderId::Ollama]
            .into_iter()
            .map(|id| self.provider(id))
    }

    pub fn provider(&self, id: ProviderId) -> Provider {
        match id {
            ProviderId::OpenAi => Provider::OpenAi(self.openai.clone()),
            ProviderId::Ollama => Provider::Ollama(self.ollama.clone()),
        }
    }
}

fn config_syntax_error(error: toml::de::Error) -> Error {
    Error::new(
        ErrorCode::InvalidConfig,
        format!(
            "invalid instance TOML at byte {}",
            error.span().map_or(0, |span| span.start)
        ),
    )
}

/// A configuration snapshot paired with the source of each defaultable value.
#[derive(Clone, Debug)]
pub struct ResolvedConfig {
    /// Effective values after validation and defaults.
    pub config: Config,
    /// Source of `logging.level`.
    pub logging_source: ValueSource,
    /// Source of `shutdown.grace_seconds`.
    pub shutdown_source: ValueSource,
    /// Source of `api.listen`.
    pub api_source: ValueSource,
    pub are_fallback_source: ValueSource,
}

/// Whether a value was explicitly set or supplied by its default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueSource {
    File,
    Default,
}

/// Accepted instance log levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Off,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

/// Configuration fields whose change requires a process restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartField {
    SchemaVersion,
    LoggingLevel,
    ApiListen,
    OpenAi,
    Ollama,
}

impl std::fmt::Display for RestartField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SchemaVersion => "schema_version",
            Self::LoggingLevel => "logging.level",
            Self::ApiListen => "api.listen",
            Self::OpenAi => "openai",
            Self::Ollama => "ollama",
        })
    }
}

/// Logging values that use defaults when their TOML table or field is absent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Logging {
    pub level: LogLevel,
}

/// Shutdown values that use defaults when their TOML table or field is absent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Shutdown {
    pub grace_seconds: u16,
}

/// Local API listener values that default when the TOML table or field is absent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Api {
    pub listen: SocketAddr,
}

/// Live-reloadable assumptions used when model bounds cannot be established.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Are {
    pub fallback_context_tokens: u64,
}

impl Default for Are {
    fn default() -> Self {
        Self {
            fallback_context_tokens: 128000,
        }
    }
}

impl Default for Logging {
    fn default() -> Self {
        Self {
            level: LogLevel::Info,
        }
    }
}
impl Default for Shutdown {
    fn default() -> Self {
        Self { grace_seconds: 30 }
    }
}
impl Default for Api {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 8765)),
        }
    }
}

/// Reads and validates a complete configuration file.
pub fn load(path: &Path) -> Result<Config, Error> {
    load_with_sources(path).map(|resolved| resolved.config)
}

/// Reads the same validated values and records which defaults were used.
pub fn load_with_sources(path: &Path) -> Result<ResolvedConfig, Error> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        Error::new(
            ErrorCode::InvalidConfig,
            format!("{}: {error}", path.display()),
        )
    })?;
    parse_with_sources(&text)
        .map_err(|error| Error::new(error.code, format!("{}: {}", path.display(), error.message)))
}

fn source_of(table: &toml::Table, section: &str, field: &str) -> ValueSource {
    if table
        .get(section)
        .and_then(|value| value.get(field))
        .is_some()
    {
        ValueSource::File
    } else {
        ValueSource::Default
    }
}

/// Lists restart-required changes without modifying either snapshot.
///
/// Shutdown grace and ARE fallback changes can be applied by reload.
pub fn restart_fields(active: &Config, candidate: &Config) -> Vec<RestartField> {
    let mut fields = Vec::new();
    if active.schema_version != candidate.schema_version {
        fields.push(RestartField::SchemaVersion);
    }
    if active.logging.level != candidate.logging.level {
        fields.push(RestartField::LoggingLevel);
    }
    if active.api.listen != candidate.api.listen {
        fields.push(RestartField::ApiListen);
    }
    if active.openai != candidate.openai {
        fields.push(RestartField::OpenAi);
    }
    if active.ollama != candidate.ollama {
        fields.push(RestartField::Ollama);
    }
    fields
}

fn parse_with_sources(text: &str) -> Result<ResolvedConfig, Error> {
    // TOML diagnostics can quote source lines containing misplaced credentials.
    let table: toml::Table = toml::from_str(text).map_err(config_syntax_error)?;
    if table.contains_key("providers") || table.contains_key("models") {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "provider/model registration was removed; select a built-in provider/model and use optional [openai] or [ollama] connection settings",
        ));
    }
    let logging_source = source_of(&table, "logging", "level");
    let shutdown_source = source_of(&table, "shutdown", "grace_seconds");
    let api_source = source_of(&table, "api", "listen");
    let are_fallback_source = source_of(&table, "are", "fallback_context_tokens");
    let config: Config = table.try_into().map_err(config_syntax_error)?;
    if config.schema_version != 1 {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "schema_version must be 1",
        ));
    }
    if !(1..=MAX_GRACE_SECONDS).contains(&config.shutdown.grace_seconds) {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            format!("shutdown.grace_seconds must be 1 through {MAX_GRACE_SECONDS}"),
        ));
    }
    if config.are.fallback_context_tokens == 0 {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "are.fallback_context_tokens must be positive",
        ));
    }
    if !config.api.listen.ip().is_loopback() || config.api.listen.port() == 0 {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "api.listen must be a loopback address with a nonzero port",
        ));
    }
    for provider in config.providers() {
        provider
            .validate()
            .map_err(|error| Error::new(ErrorCode::InvalidConfig, error.message))?;
    }
    Ok(ResolvedConfig {
        config,
        logging_source,
        shutdown_source,
        api_source,
        are_fallback_source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Config, Error> {
        parse_with_sources(text).map(|resolved| resolved.config)
    }

    #[test]
    fn are_fallback_is_positive_live_reloadable_and_source_aware() {
        let active = parse(INITIAL).unwrap();
        assert_eq!(active.are.fallback_context_tokens, 128000);
        let configured = parse("schema_version=1\n[are]\nfallback_context_tokens=64000").unwrap();
        assert!(restart_fields(&active, &configured).is_empty());
        assert_eq!(configured.are.fallback_context_tokens, 64000);
        for field in [
            "fallback_context_tokens=0",
            "fallback_context_tokens=-1",
            "fallback_context_tokens='64000'",
            "extra=1",
        ] {
            assert!(parse(&format!("schema_version=1\n[are]\n{field}")).is_err());
        }
        let path = std::env::temp_dir().join(format!("ethos-fallback-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, "schema_version=1\n[are]\n").unwrap();
        assert_eq!(
            load_with_sources(&path).unwrap().are_fallback_source,
            ValueSource::Default
        );
        std::fs::write(
            &path,
            "schema_version=1\n[are]\nfallback_context_tokens=128000",
        )
        .unwrap();
        assert_eq!(
            load_with_sources(&path).unwrap().are_fallback_source,
            ValueSource::File
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_bad_config() {
        for text in [
            "schema_version = 2",
            "schema_version = 1\nextra = true",
            "schema_version = 1\n[logging]\nextra = 1",
            "schema_version = 1\n[logging]\nlevel = \"verbose\"",
            "schema_version = 1\n[shutdown]\ngrace_seconds = 0",
            "schema_version = 1\n[shutdown]\ngrace_seconds = \"30\"",
            "schema_version = 1\n[api]\nlisten = \"0.0.0.0:8765\"",
            "schema_version = 1\n[api]\nlisten = \"127.0.0.1:0\"",
            "schema_version = 1\n[api]\nlisten = \"invalid\"",
            "schema_version = 1\n[api]\nextra = true",
            "schema_version =",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn restart_comparison_preserves_active_config() {
        let active = parse(INITIAL).unwrap();
        let live = parse("schema_version = 1\n[shutdown]\ngrace_seconds = 12").unwrap();
        assert!(restart_fields(&active, &live).is_empty());
        let restart = parse("schema_version = 1\n[logging]\nlevel = \"debug\"").unwrap();
        assert_eq!(
            restart_fields(&active, &restart),
            [RestartField::LoggingLevel]
        );
        let mixed = parse(
            "schema_version = 1\n[logging]\nlevel = \"debug\"\n[shutdown]\ngrace_seconds = 12",
        )
        .unwrap();
        assert_eq!(
            restart_fields(&active, &mixed),
            [RestartField::LoggingLevel]
        );
        assert_eq!(active.shutdown.grace_seconds, 30);
        let api = parse("schema_version = 1\n[api]\nlisten = \"127.0.0.1:8766\"").unwrap();
        assert_eq!(restart_fields(&active, &api), [RestartField::ApiListen]);
        let mixed_api = parse(
            "schema_version = 1\n[api]\nlisten = \"127.0.0.1:8766\"\n[shutdown]\ngrace_seconds = 12",
        )
        .unwrap();
        assert_eq!(
            restart_fields(&active, &mixed_api),
            [RestartField::ApiListen]
        );
        assert!(parse("schema_version = 1\n[logging]\nlevel = \"invalid\"").is_err());
        assert_eq!(active, parse(INITIAL).unwrap());
    }

    #[test]
    fn empty_tables_use_defaults() {
        let config = parse("schema_version = 1\n[logging]\n[shutdown]\n[api]").unwrap();
        assert_eq!(config.logging.level, LogLevel::Info);
        assert_eq!(config.shutdown.grace_seconds, 30);
        assert_eq!(config.api, Api::default());
        assert_eq!(parse("schema_version = 1\n").unwrap().api, Api::default());
        assert_eq!(parse(INITIAL).unwrap().openai, OpenAiProvider::default());
        assert_eq!(parse(INITIAL).unwrap().ollama, OllamaProvider::default());
    }

    #[test]
    fn built_in_connection_settings_are_optional_strict_and_restart_required() {
        let active = parse(INITIAL).unwrap();
        let candidate = parse("schema_version=1\n[ollama]\ntimeout_seconds=60").unwrap();
        assert_eq!(
            candidate.ollama.base_url,
            OllamaProvider::default().base_url
        );
        assert_eq!(restart_fields(&active, &candidate), [RestartField::Ollama]);
        for text in [
            "schema_version=1\n[[providers]]\nid='custom'",
            "schema_version=1\n[[models]]\nname='custom'",
        ] {
            assert!(
                parse(text)
                    .unwrap_err()
                    .message
                    .contains("registration was removed")
            );
        }
        assert!(parse("schema_version=1\n[openai]\nid='custom'").is_err());
        assert!(parse("schema_version=1\n[ollama]\ntimeout_seconds=0").is_err());
        let error = parse("schema_version=1\n[openai]\napi_key='private-test-secret'").unwrap_err();
        assert!(!error.message.contains("private-test-secret"));
    }

    #[test]
    fn loaded_value_sources_follow_explicit_fields() {
        let path = std::env::temp_dir().join(format!("ethos-config-{}", uuid::Uuid::new_v4()));
        std::fs::write(
            &path,
            "schema_version = 1\n[logging]\nlevel = \"debug\"\n[api]\n",
        )
        .unwrap();
        let resolved = load_with_sources(&path).unwrap();
        assert_eq!(resolved.config, load(&path).unwrap());
        assert_eq!(resolved.logging_source, ValueSource::File);
        assert_eq!(resolved.shutdown_source, ValueSource::Default);
        assert_eq!(resolved.api_source, ValueSource::Default);
        std::fs::remove_file(path).unwrap();
    }
}
