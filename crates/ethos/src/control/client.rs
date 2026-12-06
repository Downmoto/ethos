//! Host client for the private control socket protocol.

use super::{MAX_REQUEST, Operation, control_io};
use ethos_core::{Error, ErrorCode};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// Sends one operation and interprets the versioned response and stable error code.
pub async fn request(path: &Path, operation: Operation) -> Result<serde_json::Value, Error> {
    let stream = UnixStream::connect(path).await.map_err(control_io)?;
    request_connected(stream, operation).await
}

/// None means no connection was established and no mutation was submitted.
pub async fn request_token(
    path: &Path,
    operation: Operation,
) -> Result<Option<serde_json::Value>, Error> {
    let stream = match UnixStream::connect(path).await {
        Ok(stream) => stream,
        Err(_) => return Ok(None),
    };
    request_connected(stream, operation)
        .await
        .map(Some)
        .map_err(|error| {
            if error.code == ErrorCode::Unavailable {
                Error::new(
                    ErrorCode::Unavailable,
                    "credential outcome is uncertain; rotate explicitly to recover",
                )
            } else {
                error
            }
        })
}

async fn request_connected(
    mut stream: UnixStream,
    operation: Operation,
) -> Result<serde_json::Value, Error> {
    let request = serde_json::json!({"v":1,"op":operation}).to_string();
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(control_io)?;
    stream.shutdown().await.map_err(control_io)?;
    let mut bytes = Vec::new();
    (&mut stream)
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(control_io)?;
    if bytes.len() as u64 > MAX_REQUEST {
        return Err(Error::new(
            ErrorCode::Unavailable,
            "control response exceeds 64 KiB",
        ));
    }
    parse_response(&bytes)
}

fn parse_response(bytes: &[u8]) -> Result<serde_json::Value, Error> {
    let response: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| {
        Error::new(
            ErrorCode::Unavailable,
            format!("invalid control response: {e}"),
        )
    })?;
    if response["v"] != 1 {
        return Err(Error::new(
            ErrorCode::Unavailable,
            "unsupported control response version",
        ));
    }
    match response["ok"].as_bool() {
        Some(true) => response
            .get("data")
            .cloned()
            .ok_or_else(|| Error::new(ErrorCode::Unavailable, "control response is missing data")),
        Some(false) => {
            let code = serde_json::from_value(response["error"]["code"].clone())
                .unwrap_or(ErrorCode::Unavailable);
            Err(Error::new(
                code,
                response["error"]["message"]
                    .as_str()
                    .unwrap_or("control request failed"),
            ))
        }
        None => Err(Error::new(
            ErrorCode::Unavailable,
            "control response has no outcome",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    #[test]
    fn malformed_responses_keep_their_existing_errors() {
        for (response, expected) in [
            (b"not json".as_slice(), "invalid control response"),
            (
                br#"{"v":2,"ok":true,"data":{}}"#,
                "unsupported control response version",
            ),
            (br#"{"v":1}"#, "control response has no outcome"),
            (br#"{"v":1,"ok":true}"#, "control response is missing data"),
            (
                br#"{"v":1,"ok":false,"error":{}}"#,
                "control request failed",
            ),
        ] {
            let error = parse_response(response).unwrap_err();
            assert_eq!(error.code, ErrorCode::Unavailable);
            assert!(error.message.starts_with(expected), "{}", error.message);
        }
    }

    #[tokio::test]
    async fn lost_token_response_reports_uncertain_outcome() {
        let path = std::env::temp_dir().join(format!(
            "ethos-control-client-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let client_path = path.clone();
        let client =
            tokio::spawn(
                async move { request_token(&client_path, Operation::ApiTokenRotate).await },
            );
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request_bytes = Vec::new();
        stream.read_to_end(&mut request_bytes).await.unwrap();
        let request: serde_json::Value = serde_json::from_slice(&request_bytes).unwrap();
        assert_eq!(request["op"], "api_token_rotate");
        drop(stream);
        let error = client.await.unwrap().unwrap_err();
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(
            error.message,
            "credential outcome is uncertain; rotate explicitly to recover"
        );
        drop(listener);
        std::fs::remove_file(path).unwrap();
    }
}
