//! Dedicated, credential-free transport for the full upstream document.

use super::{MAX_DOCUMENT_BYTES, Metadata};
use crate::{Error, ErrorCode};
use reqwest::{Client, StatusCode, header};
use std::time::Duration;

pub const SOURCE: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
pub const MAX_ETAG_BYTES: usize = 1024;

pub enum Download {
    NotModified,
    Updated {
        document: Vec<u8>,
        metadata: Metadata,
        etag: Option<String>,
    },
}

pub struct MetadataClient {
    http: Client,
    source: String,
}

fn unavailable() -> Error {
    Error::new(
        ErrorCode::MetadataUnavailable,
        "model metadata download failed",
    )
}

impl MetadataClient {
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            http: Client::builder()
                .timeout(Duration::from_secs(15))
                .connect_timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .referer(false)
                .build()
                .map_err(|_| unavailable())?,
            source: SOURCE.to_owned(),
        })
    }

    /// Supply the validated cache's ETag at startup; None forces a fresh GET.
    /// Callers publish only after persisting an Updated result successfully.
    pub async fn fetch(&self, etag: Option<&str>) -> Result<Download, Error> {
        let mut request = self.http.get(&self.source);
        if let Some(etag) = etag {
            if etag.len() > MAX_ETAG_BYTES {
                return Err(unavailable());
            }
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        let mut response = request.send().await.map_err(|_| unavailable())?;
        if response.status() == StatusCode::NOT_MODIFIED && etag.is_some() {
            return Ok(Download::NotModified);
        }
        if response.status() != StatusCode::OK
            || response
                .content_length()
                .is_some_and(|length| length > MAX_DOCUMENT_BYTES as u64)
        {
            return Err(unavailable());
        }
        let etag = response
            .headers()
            .get(header::ETAG)
            .map(|value| {
                let value = value.to_str().map_err(|_| unavailable())?;
                if value.len() > MAX_ETAG_BYTES {
                    return Err(unavailable());
                }
                Ok(value.to_owned())
            })
            .transpose()?;
        let mut document = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            if chunk.len() > MAX_DOCUMENT_BYTES - document.len() {
                return Err(unavailable());
            }
            document.extend_from_slice(&chunk);
        }
        let metadata = Metadata::parse(&document)?;
        Ok(Download::Updated {
            document,
            metadata,
            etag,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        task::JoinHandle,
    };

    async fn server(response: Vec<u8>) -> (MetadataClient, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = MetadataClient::new().unwrap();
        client.source = format!("http://{}/metadata", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
                assert!(request.len() < 8192);
            }
            // Oversized responses can be rejected before the server finishes.
            let _ = socket.write_all(&response).await;
            String::from_utf8(request).unwrap().to_ascii_lowercase()
        });
        (client, task)
    }

    #[tokio::test]
    async fn downloads_validates_and_retains_raw_bytes_and_validator() {
        let body = include_bytes!("../../tests/fixtures/litellm-sample.json");
        for validator in [Some("W/\"revision-2\""), None] {
            let header = validator
                .map(|value| format!("ETag: {value}\r\n"))
                .unwrap_or_default();
            let mut response = format!(
                "HTTP/1.1 200 OK\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            response.extend_from_slice(body);
            let (client, serving) = server(response).await;
            let Download::Updated {
                document,
                metadata,
                etag,
            } = client.fetch(Some("\"revision-1\"")).await.unwrap()
            else {
                panic!("expected new metadata");
            };
            assert_eq!(document, body);
            assert_eq!(metadata.models.len(), 3);
            assert_eq!(etag.as_deref(), validator);
            let request = serving.await.unwrap();
            assert!(request.contains("if-none-match: \"revision-1\"\r\n"));
            assert!(!request.contains("authorization:"));
            assert!(!request.contains("cookie:"));
        }
    }

    #[tokio::test]
    async fn conditional_get_and_forced_get_have_distinct_behaviour() {
        let response = b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n";
        let (client, serving) = server(response.to_vec()).await;
        assert!(matches!(
            client.fetch(Some("\"revision\"")).await.unwrap(),
            Download::NotModified
        ));
        assert!(serving.await.unwrap().contains("if-none-match:"));
        let (client, serving) = server(response.to_vec()).await;
        assert_eq!(
            client.fetch(None).await.err().unwrap().code,
            ErrorCode::MetadataUnavailable
        );
        assert!(!serving.await.unwrap().contains("if-none-match:"));
    }

    #[tokio::test]
    async fn rejects_redirects_remote_errors_invalid_data_and_oversized_responses() {
        for response in [
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/secret\r\nContent-Length: 0\r\n\r\n".to_owned(),
            "HTTP/1.1 503 Unavailable\r\nContent-Length: 6\r\n\r\nsecret".to_owned(),
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_owned(),
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", MAX_DOCUMENT_BYTES + 1),
            format!("HTTP/1.1 200 OK\r\nETag: {}\r\nContent-Length: 0\r\n\r\n", "x".repeat(MAX_ETAG_BYTES + 1)),
        ] {
            let (client, serving) = server(response.into_bytes()).await;
            let error = client.fetch(None).await.err().expect("response must fail");
            assert!(!error.message.contains("secret"));
            serving.await.unwrap();
        }
        // Enforce the byte limit even when the server omits Content-Length.
        let mut response = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        response.resize(response.len() + MAX_DOCUMENT_BYTES + 1, b' ');
        let (client, serving) = server(response).await;
        assert_eq!(
            client.fetch(None).await.err().unwrap().code,
            ErrorCode::MetadataUnavailable
        );
        serving.await.unwrap();
    }

    #[tokio::test]
    async fn times_out_while_waiting_for_a_response_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = MetadataClient {
            http: Client::builder()
                .timeout(Duration::from_millis(200))
                .build()
                .unwrap(),
            source: format!("http://{}/metadata", listener.local_addr().unwrap()),
        };
        let serving = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n")
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        assert_eq!(
            client.fetch(None).await.err().unwrap().code,
            ErrorCode::MetadataUnavailable
        );
        serving.abort();
        let _ = serving.await;
    }
}
