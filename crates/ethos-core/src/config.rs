use crate::Error;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const INITIAL: &str =
    "schema_version = 1\n\n[logging]\nlevel = \"info\"\n\n[shutdown]\ngrace_seconds = 30\n";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema_version: u32,
    #[serde(default)]
    pub logging: Logging,
    #[serde(default)]
    pub shutdown: Shutdown,
}

#[derive(Clone, Debug)]
pub struct ResolvedConfig {
    pub config: Config,
    pub logging_source: &'static str,
    pub shutdown_source: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Logging {
    pub level: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Shutdown {
    pub grace_seconds: u16,
}

impl Default for Logging {
    fn default() -> Self {
        Self {
            level: "info".into(),
        }
    }
}
impl Default for Shutdown {
    fn default() -> Self {
        Self { grace_seconds: 30 }
    }
}

pub fn load(path: &Path) -> Result<Config, Error> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::new("invalid_config", format!("{}: {e}", path.display())))?;
    parse(&text).map_err(|e| Error::new(e.code, format!("{}: {}", path.display(), e.message)))
}

pub fn load_with_sources(path: &Path) -> Result<ResolvedConfig, Error> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::new("invalid_config", format!("{}: {e}", path.display())))?;
    let config = parse(&text)
        .map_err(|e| Error::new(e.code, format!("{}: {}", path.display(), e.message)))?;
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| {
        Error::new("invalid_config", format!("{}: {e}", path.display()))
    })?;
    let logging_source = if table
        .get("logging")
        .and_then(|value| value.get("level"))
        .is_some()
    {
        "file"
    } else {
        "default"
    };
    let shutdown_source = if table
        .get("shutdown")
        .and_then(|value| value.get("grace_seconds"))
        .is_some()
    {
        "file"
    } else {
        "default"
    };
    Ok(ResolvedConfig {
        config,
        logging_source,
        shutdown_source,
    })
}

pub fn restart_fields(active: &Config, candidate: &Config) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if active.schema_version != candidate.schema_version {
        fields.push("schema_version");
    }
    if active.logging.level != candidate.logging.level {
        fields.push("logging.level");
    }
    fields
}

fn parse(text: &str) -> Result<Config, Error> {
    let config: Config =
        toml::from_str(text).map_err(|e| Error::new("invalid_config", e.to_string()))?;
    if config.schema_version != 1 {
        return Err(Error::new("invalid_config", "schema_version must be 1"));
    }
    if !matches!(
        config.logging.level.as_str(),
        "off" | "error" | "warn" | "info" | "debug" | "trace"
    ) {
        return Err(Error::new(
            "invalid_config",
            "logging.level must be off, error, warn, info, debug, or trace",
        ));
    }
    if !(1..=600).contains(&config.shutdown.grace_seconds) {
        return Err(Error::new(
            "invalid_config",
            "shutdown.grace_seconds must be 1 through 600",
        ));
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
        assert_eq!(restart_fields(&active, &restart), ["logging.level"]);
        let mixed = parse(
            "schema_version = 1\n[logging]\nlevel = \"debug\"\n[shutdown]\ngrace_seconds = 12",
        )
        .unwrap();
        assert_eq!(restart_fields(&active, &mixed), ["logging.level"]);
        assert_eq!(active.shutdown.grace_seconds, 30);
        assert!(parse("schema_version = 1\n[logging]\nlevel = \"invalid\"").is_err());
        assert_eq!(active, parse(INITIAL).unwrap());
    }

    #[test]
    fn empty_tables_use_defaults() {
        let config = parse("schema_version = 1\n[logging]\n[shutdown]").unwrap();
        assert_eq!(config.logging.level, "info");
        assert_eq!(config.shutdown.grace_seconds, 30);
    }
}
