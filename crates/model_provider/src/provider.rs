//! Built-in providers and optional connection settings. Credentials stay separate.

use crate::{Error, ErrorCode};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use url::Url;

mod chat;
mod ollama;

/// Whether these bytes can be used as a bearer token.
pub fn valid_bearer_token(token: &[u8]) -> bool {
    !token.is_empty() && token.iter().all(|byte| byte.is_ascii_graphic())
}

pub use chat::{Generation, PreparedGeneration, PricingQualifiers};

/// Wire format for a generation request and its streamed response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GenerationProtocol {
    ChatCompletions,
    OllamaChat,
}

impl GenerationProtocol {
    /// Stable API surface used by the catalogue and persisted request ledger.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat-completions",
            Self::OllamaChat => "ollama-chat",
        }
    }
}

/// The provider implementations available in this build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    OpenAi,
    Ollama,
}

impl ProviderId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Ollama => "ollama",
        }
    }
}

impl std::str::FromStr for ProviderId {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self, Error> {
        match value {
            "openai" => Ok(Self::OpenAi),
            "ollama" => Ok(Self::Ollama),
            _ => Err(Error::new(
                ErrorCode::InvalidConfig,
                "unknown built-in provider",
            )),
        }
    }
}

/// Selects a built-in provider at the first separator; model names stay opaque.
pub fn selected_model(reference: &str) -> Result<(ProviderId, &str), Error> {
    let (provider, model) = reference
        .split_once('/')
        .filter(|(provider, model)| !provider.trim().is_empty() && !model.trim().is_empty())
        .ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidConfig,
                "model must be provider/model with a nonempty model name",
            )
        })?;
    Ok((provider.parse()?, model))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpenAiProvider {
    pub base_url: String,
    pub timeout_seconds: u32,
    pub trusted_local_transport: bool,
}

impl OpenAiProvider {
    const DEFAULT_BASE_URL: &'static str = "https://api.openai.com/v1";
}

impl Default for OpenAiProvider {
    fn default() -> Self {
        Self {
            base_url: Self::DEFAULT_BASE_URL.into(),
            timeout_seconds: 120,
            trusted_local_transport: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OllamaProvider {
    pub base_url: String,
    pub timeout_seconds: u32,
    pub trusted_local_transport: bool,
}

impl Default for OllamaProvider {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:11434/v1".into(),
            timeout_seconds: 120,
            trusted_local_transport: false,
        }
    }
}

/// Selected implementation with its captured connection settings.
/// Serialisation emits only the settings. Turn records store the provider ID separately.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Provider {
    OpenAi(OpenAiProvider),
    Ollama(OllamaProvider),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialRequirement {
    Required,
    Optional,
}

impl CredentialRequirement {
    fn bearer(self, credential: Option<&[u8]>, invalid: ErrorCode) -> Result<Option<&str>, Error> {
        match credential {
            Some(bytes) if valid_bearer_token(bytes) => {
                Ok(Some(std::str::from_utf8(bytes).expect("validated ASCII")))
            }
            Some(_) => Err(Error::new(invalid, "invalid provider credential")),
            None if self == Self::Required => Err(Error::new(
                ErrorCode::Authentication,
                "provider credential is required",
            )),
            None => Ok(None),
        }
    }
}

/// A provider-owned metadata endpoint, bound to the selected connection.
#[derive(Clone, Copy)]
pub enum ModelDiscovery<'a> {
    Ollama(&'a OllamaProvider),
}

impl ModelDiscovery<'_> {
    pub fn credential_requirement(self) -> CredentialRequirement {
        match self {
            Self::Ollama(_) => CredentialRequirement::Optional,
        }
    }

    pub async fn discover_until(
        self,
        model: &str,
        credential: Option<&[u8]>,
        deadline: std::time::Instant,
    ) -> Result<crate::metadata::ProviderMetadata, Error> {
        let token = self
            .credential_requirement()
            .bearer(credential, ErrorCode::InvalidConfig)?;
        match self {
            Self::Ollama(settings) => settings.discover_until(model, token, deadline).await,
        }
    }
}

impl Provider {
    pub fn generation_protocol(&self) -> GenerationProtocol {
        match self {
            Self::OpenAi(_) => GenerationProtocol::ChatCompletions,
            Self::Ollama(_) => GenerationProtocol::OllamaChat,
        }
    }

    pub fn generation_credential(&self) -> CredentialRequirement {
        match self {
            Self::OpenAi(_) => CredentialRequirement::Required,
            Self::Ollama(_) => CredentialRequirement::Optional,
        }
    }

    /// Catalogue-only providers receive no discovery requests or credentials.
    pub fn discovery(&self) -> Option<ModelDiscovery<'_>> {
        match self {
            Self::OpenAi(_) => None,
            Self::Ollama(settings) => Some(ModelDiscovery::Ollama(settings)),
        }
    }

    pub fn id(&self) -> ProviderId {
        match self {
            Self::OpenAi(_) => ProviderId::OpenAi,
            Self::Ollama(_) => ProviderId::Ollama,
        }
    }

    fn connection(&self) -> (&str, u32, bool) {
        match self {
            Self::OpenAi(p) => (&p.base_url, p.timeout_seconds, p.trusted_local_transport),
            Self::Ollama(p) => (&p.base_url, p.timeout_seconds, p.trusted_local_transport),
        }
    }

    /// Builds the provider transport without automatic redirects or retries.
    /// The ARE records and decides retries separately for every model request.
    pub fn http_client(&self) -> Result<reqwest::Client, Error> {
        self.validate()?;
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(self.connection().1.into()))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .build()
            .map_err(|_| {
                Error::new(
                    ErrorCode::InvalidConfig,
                    "could not build provider HTTP client",
                )
            })
    }

    /// Checks the destination before attaching a credential or sending bytes.
    pub fn validate_origin(&self, destination: &Url) -> Result<(), Error> {
        if self.url()?.origin() != destination.origin()
            || !destination.username().is_empty()
            || destination.password().is_some()
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "provider request origin does not match the selected provider",
            ));
        }
        Ok(())
    }

    /// Validates transport policy without including untrusted URL text in errors.
    pub fn validate(&self) -> Result<(), Error> {
        self.url()?;
        if !(1..=3600).contains(&self.connection().1) {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "provider timeout_seconds must be 1 through 3600",
            ));
        }
        Ok(())
    }

    /// Returns the validated base URL; adapters must enforce its origin on redirects.
    pub fn url(&self) -> Result<Url, Error> {
        let (base_url, _, trusted_local_transport) = self.connection();
        validate_base_url(base_url, trusted_local_transport)
    }
}

/// Validates the shape and transport policy of a provider base URL.
pub fn validate_base_url(base_url: &str, trusted_local_transport: bool) -> Result<Url, Error> {
    if base_url
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b == b'\\')
    {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "invalid provider base URL",
        ));
    }
    let url = Url::parse(base_url)
        .map_err(|_| Error::new(ErrorCode::InvalidConfig, "invalid provider base URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || base_url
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
    if url.scheme() == "http" && !loopback && !trusted_local_transport {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "cleartext non-loopback provider requires trusted_local_transport",
        ));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(base_url: &str) -> Provider {
        Provider::Ollama(OllamaProvider {
            base_url: base_url.into(),
            ..Default::default()
        })
    }

    #[test]
    fn connection_snapshots_preserve_the_settings_without_a_variant_tag() {
        let openai = OpenAiProvider {
            timeout_seconds: 42,
            ..Default::default()
        };
        let ollama = OllamaProvider {
            base_url: "http://localhost:1234/v1".into(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&Provider::OpenAi(openai.clone())).unwrap(),
            serde_json::to_string(&openai).unwrap()
        );
        assert_eq!(
            serde_json::to_string(&Provider::Ollama(ollama.clone())).unwrap(),
            serde_json::to_string(&ollama).unwrap()
        );
    }

    #[test]
    fn validates_transport_and_redacts_rejected_urls() {
        for url in [
            "https://api.openai.com/v1",
            "http://127.0.0.1:11434/v1",
            "http://[::1]:11434/v1",
        ] {
            provider(url).validate().unwrap();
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
            let error = provider(url).validate().unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidConfig);
            assert!(!error.to_string().contains("secret"));
        }
        let mut trusted = provider("http://192.168.1.2:11434/v1");
        if let Provider::Ollama(settings) = &mut trusted {
            settings.trusted_local_transport = true;
        }
        trusted.validate().unwrap();
    }

    #[test]
    fn built_in_ids_and_defaults_need_no_registration() {
        assert_eq!("openai".parse::<ProviderId>().unwrap(), ProviderId::OpenAi);
        assert_eq!("ollama".parse::<ProviderId>().unwrap(), ProviderId::Ollama);
        for id in ["", "OpenAI", "local", "../openai", "google"] {
            assert!(id.parse::<ProviderId>().is_err());
        }
        let openai: OpenAiProvider = toml::from_str("").unwrap();
        let ollama: OllamaProvider = toml::from_str("timeout_seconds=60").unwrap();
        assert_eq!(openai.base_url, "https://api.openai.com/v1");
        assert_eq!(ollama.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(ollama.timeout_seconds, 60);
        assert!(toml::from_str::<OpenAiProvider>("id='custom'").is_err());
        assert!(toml::from_str::<OllamaProvider>("auth='none'").is_err());
    }

    #[test]
    fn destination_must_keep_the_configured_origin() {
        let provider = provider("https://api.openai.com/v1");
        provider
            .validate_origin(&Url::parse("https://api.openai.com:443/v1/chat/completions").unwrap())
            .unwrap();
        for url in [
            "http://api.openai.com/v1",
            "https://api.openai.com:444/v1",
            "https://other.example/v1",
            "https://user:secret@api.openai.com/v1",
        ] {
            let error = provider
                .validate_origin(&Url::parse(url).unwrap())
                .unwrap_err();
            assert!(!error.message.contains("secret"));
        }
    }

    #[tokio::test]
    async fn client_does_not_follow_same_or_cross_origin_redirects() {
        use std::time::Duration;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        for same_origin in [true, false] {
            let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = source.local_addr().unwrap();
            let destination = if same_origin {
                origin
            } else {
                target.local_addr().unwrap()
            };
            let serving = tokio::spawn(async move {
                let (mut socket, _) = source.accept().await.unwrap();
                let mut buffer = [0; 4096];
                assert!(socket.read(&mut buffer).await.unwrap() > 0);
                socket.write_all(format!("HTTP/1.1 302 Found\r\nLocation: http://{destination}/elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            });
            let provider = provider(&format!("http://{origin}/v1"));
            let response = tokio::time::timeout(
                Duration::from_secs(2),
                provider
                    .http_client()
                    .unwrap()
                    .get(provider.url().unwrap())
                    .send(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::FOUND);
            serving.await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(20), target.accept())
                    .await
                    .is_err()
            );
        }
    }
}
