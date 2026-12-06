//! Strict provider profiles. Credentials never belong in a profile.

use crate::{Error, ErrorCode};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use url::Url;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderProfile {
    pub id: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub auth: Authentication,
    pub metadata: Metadata,
    pub timeout_seconds: u32,
    #[serde(default)]
    pub trusted_local_transport: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenaiChat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Authentication {
    Bearer,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metadata {
    Ollama,
    None,
}

/// Safe single-component identifier used in configuration and managed secrets.
pub fn validate_id(id: &str) -> Result<(), Error> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "provider ID must contain 1 through 128 ASCII letters, digits, underscores, or hyphens",
        ));
    }
    Ok(())
}

impl ProviderProfile {
    /// Validates transport policy without including untrusted URL text in errors.
    pub fn validate(&self) -> Result<(), Error> {
        validate_id(&self.id)?;
        self.url()?;
        if !(1..=3600).contains(&self.timeout_seconds) {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "provider timeout_seconds must be 1 through 3600",
            ));
        }
        Ok(())
    }

    /// Returns the validated base URL; adapters must enforce its origin on redirects.
    pub fn url(&self) -> Result<Url, Error> {
        if self
            .base_url
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b == b'\\')
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "invalid provider base URL",
            ));
        }
        let url = Url::parse(&self.base_url)
            .map_err(|_| Error::new(ErrorCode::InvalidConfig, "invalid provider base URL"))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || self
                .base_url
                .split('/')
                .nth(2)
                .is_some_and(|authority| authority.contains('@'))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.port() == Some(0)
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "provider URL must be an HTTP origin and path without credentials, query, or fragment",
            ));
        }
        let loopback = match url.host() {
            Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
            Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
            _ => false,
        };
        if url.scheme() == "http" && !loopback && !self.trusted_local_transport {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "cleartext non-loopback provider requires trusted_local_transport",
            ));
        }
        Ok(url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(base_url: &str) -> ProviderProfile {
        ProviderProfile {
            id: "local".into(),
            kind: ProviderKind::OpenaiChat,
            base_url: base_url.into(),
            auth: Authentication::None,
            metadata: Metadata::Ollama,
            timeout_seconds: 30,
            trusted_local_transport: false,
        }
    }

    #[test]
    fn validates_transport_and_redacts_rejected_urls() {
        for url in [
            "https://api.openai.com/v1",
            "http://127.0.0.1:11434/v1",
            "http://[::1]:11434/v1",
        ] {
            profile(url).validate().unwrap();
        }
        for url in [
            "http://remote/v1",
            "https://user:secret@host/v1",
            "file:///tmp/key",
            "https://host/v1?key=secret",
            "https://host/v1#secret",
            "https://host:0/v1",
            " https://host/v1",
        ] {
            let error = profile(url).validate().unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidConfig);
            assert!(!error.to_string().contains("secret"));
        }
        let mut trusted = profile("http://192.168.1.2:11434/v1");
        trusted.trusted_local_transport = true;
        trusted.validate().unwrap();
    }

    #[test]
    fn rejects_unsafe_ids_and_unknown_profile_fields() {
        for id in ["", ".", "..", "a/b", "a\\b", "a.b", "é"] {
            assert!(validate_id(id).is_err());
        }
        validate_id("openai-primary_1").unwrap();
        let text = "id='local'\nkind='openai_chat'\nbase_url='http://127.0.0.1:11434/v1'\nauth='none'\nmetadata='ollama'\ntimeout_seconds=30\n";
        let parsed: ProviderProfile = toml::from_str(text).unwrap();
        assert!(!parsed.trusted_local_transport);
        assert!(toml::from_str::<ProviderProfile>(&format!("{text}key='secret'\n")).is_err());
    }
}
