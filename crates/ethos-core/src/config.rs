//! Strict instance configuration and the sources of effective values.

use crate::{Error, ErrorCode};
pub use model_provider::profile::ProviderProfile;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::Path;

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
    /// Restart-class provider profiles; credentials are stored separately.
    #[serde(default)]
    pub providers: Vec<ProviderProfile>,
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
    Providers,
}

impl std::fmt::Display for RestartField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SchemaVersion => "schema_version",
            Self::LoggingLevel => "logging.level",
            Self::ApiListen => "api.listen",
            Self::Providers => "providers",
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
    read_config(path).map(|(_, config)| config)
}

/// Reads the same validated values and records which defaults were used.
pub fn load_with_sources(path: &Path) -> Result<ResolvedConfig, Error> {
    let (text, config) = read_config(path)?;
    let table: toml::Table = text.parse().map_err(|error: toml::de::Error| {
        Error::new(
            ErrorCode::InvalidConfig,
            format!("{}: {error}", path.display()),
        )
    })?;
    let logging_source = source_of(&table, "logging", "level");
    let shutdown_source = source_of(&table, "shutdown", "grace_seconds");
    let api_source = source_of(&table, "api", "listen");
    Ok(ResolvedConfig {
        config,
        logging_source,
        shutdown_source,
        api_source,
    })
}

fn read_config(path: &Path) -> Result<(String, Config), Error> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        Error::new(
            ErrorCode::InvalidConfig,
            format!("{}: {error}", path.display()),
        )
    })?;
    let config = parse(&text).map_err(|error| {
        Error::new(error.code, format!("{}: {}", path.display(), error.message))
    })?;
    Ok((text, config))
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
/// `shutdown.grace_seconds` is omitted because it can be applied by reload.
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
    if active.providers != candidate.providers {
        fields.push(RestartField::Providers);
    }
    fields
}

fn parse(text: &str) -> Result<Config, Error> {
    // TOML diagnostics can quote source lines containing misplaced credentials.
    let config: Config = toml::from_str(text).map_err(|e: toml::de::Error| {
        Error::new(
            ErrorCode::InvalidConfig,
            format!(
                "invalid instance TOML at byte {}",
                e.span().map_or(0, |span| span.start)
            ),
        )
    })?;
    if config.schema_version != 1 {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "schema_version must be 1",
        ));
    }
    if !(1..=600).contains(&config.shutdown.grace_seconds) {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "shutdown.grace_seconds must be 1 through 600",
        ));
    }
    if !config.api.listen.ip().is_loopback() || config.api.listen.port() == 0 {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "api.listen must be a loopback address with a nonzero port",
        ));
    }
    let mut ids = std::collections::HashSet::new();
    for profile in &config.providers {
        profile
            .validate()
            .map_err(|error| Error::new(ErrorCode::InvalidConfig, error.message))?;
        if !ids.insert(&profile.id) {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "duplicate provider profile ID",
            ));
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(parse(INITIAL).unwrap().providers.is_empty());
    }

    #[test]
    fn provider_profiles_are_strict_unique_and_restart_required() {
        let profile = "[[providers]]\nid='openai'\nkind='openai_chat'\nbase_url='https://api.openai.com/v1'\nauth='bearer'\nmetadata='none'\ntimeout_seconds=60\n";
        let candidate = parse(&format!("schema_version=1\n{profile}")).unwrap();
        assert_eq!(candidate.providers.len(), 1);
        assert_eq!(
            restart_fields(&parse(INITIAL).unwrap(), &candidate),
            [RestartField::Providers]
        );
        assert!(parse(&format!("schema_version=1\n{profile}{profile}")).is_err());
        assert!(parse(&format!("schema_version=1\n{profile}extra=true\n")).is_err());
        let error = parse(&format!(
            "schema_version=1\n{profile}api_key='private-test-secret'\n"
        ))
        .unwrap_err();
        assert!(!error.message.contains("private-test-secret"));
        assert!(
            parse(&format!(
                "schema_version=1\n{}",
                profile.replace("timeout_seconds=60", "timeout_seconds=0")
            ))
            .is_err()
        );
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
