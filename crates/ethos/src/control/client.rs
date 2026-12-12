//! Host client for the private control socket protocol.

use super::{MAX_REQUEST, Operation, Request, Response};
use ethos_core::{Error, ErrorCode};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// None means no connection was established and no mutation was submitted.
pub async fn request(
    path: &Path,
    operation: Operation,
) -> Result<Option<serde_json::Value>, Error> {
    let stream = match UnixStream::connect(path).await {
        Ok(stream) => stream,
        Err(_) => return Ok(None),
    };
    let request = Request {
        v: 1,
        op: operation,
    };
    let response = request_connected(stream, &request).await.map_err(|error| {
        match (error.code, &request.op) {
            (ErrorCode::Unavailable, Operation::ApiTokenCreate | Operation::ApiTokenRotate) => {
                Error::new(
                    ErrorCode::Unavailable,
                    "credential outcome is uncertain; rotate explicitly to recover",
                )
            }
            (
                ErrorCode::Unavailable,
                Operation::ProviderCredentialSet { .. }
                | Operation::ProviderCredentialRemove { .. },
            ) => Error::new(
                ErrorCode::Unavailable,
                "provider credential outcome is uncertain; set or remove it explicitly to recover",
            ),
            _ => error,
        }
    })?;
    response.result.map(Some)
}

async fn request_connected(mut stream: UnixStream, request: &Request) -> Result<Response, Error> {
    let request = serde_json::to_vec(request).map_err(|_| {
        Error::new(
            ErrorCode::InvalidRequest,
            "could not encode control request",
        )
    })?;
    if request.len() as u64 > MAX_REQUEST {
        return Err(Error::new(
            ErrorCode::InvalidRequest,
            "control request exceeds 64 KiB",
        ));
    }
    stream
        .write_all(&request)
        .await
        .map_err(super::control_io)?;
    stream.shutdown().await.map_err(super::control_io)?;
    let mut bytes = Vec::new();
    (&mut stream)
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(super::control_io)?;
    if bytes.len() as u64 > MAX_REQUEST {
        return Err(Error::new(
            ErrorCode::Unavailable,
            "control response exceeds 64 KiB",
        ));
    }
    parse_response(&bytes)
}

fn parse_response(bytes: &[u8]) -> Result<Response, Error> {
    let response: Response = serde_json::from_slice(bytes)
        .map_err(|_| Error::new(ErrorCode::Unavailable, "invalid control response"))?;
    if response.v != 1 {
        return Err(Error::new(
            ErrorCode::Unavailable,
            "unsupported control response version",
        ));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    #[test]
    fn rejects_malformed_responses_and_unsupported_versions() {
        for (response, expected) in [
            (b"not json".as_slice(), "invalid control response"),
            (
                br#"{"v":2,"result":{"Ok":{}}}"#,
                "unsupported control response version",
            ),
            (br#"{"v":1}"#, "invalid control response"),
            (
                br#"{"v":1,"result":{"Err":{}}}"#,
                "invalid control response",
            ),
            (br#"{"v":1,"ok":true}"#, "invalid control response"),
            (
                br#"{"v":1,"ok":false,"error":{}}"#,
                "invalid control response",
            ),
        ] {
            let Err(error) = parse_response(response) else {
                panic!("malformed response was accepted");
            };
            assert_eq!(error.code, ErrorCode::Unavailable);
            assert!(error.message.starts_with(expected), "{}", error.message);
        }
    }

    #[test]
    fn decodes_success_and_preserves_daemon_errors() {
        let success = Response::new(Ok(serde_json::json!({"state":"ready"})));
        assert_eq!(
            parse_response(&serde_json::to_vec(&success).unwrap())
                .unwrap()
                .result
                .unwrap()["state"],
            "ready"
        );
        let failure = Response::new(Err(Error::new(
            ErrorCode::RestartRequired,
            "restart required",
        )));
        let error = parse_response(&serde_json::to_vec(&failure).unwrap())
            .unwrap()
            .result
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RestartRequired);
        assert_eq!(error.message, "restart required");
    }

    #[tokio::test]
    async fn token_request_distinguishes_a_lost_reply_from_a_reported_failure() {
        let path = std::env::temp_dir().join(format!(
            "ethos-control-client-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let listener = UnixListener::bind(&path).unwrap();
        for (reply, expected) in [
            (
                None,
                "credential outcome is uncertain; rotate explicitly to recover",
            ),
            (
                Some("credential storage unavailable"),
                "credential storage unavailable",
            ),
        ] {
            let client_path = path.clone();
            let client =
                tokio::spawn(async move { request(&client_path, Operation::ApiTokenRotate).await });
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request_bytes = Vec::new();
            stream.read_to_end(&mut request_bytes).await.unwrap();
            let request: serde_json::Value = serde_json::from_slice(&request_bytes).unwrap();
            assert_eq!(request["op"], "api_token_rotate");
            if let Some(message) = reply {
                let response = Response::new(Err(Error::new(ErrorCode::Unavailable, message)));
                stream
                    .write_all(&serde_json::to_vec(&response).unwrap())
                    .await
                    .unwrap();
            }
            drop(stream);
            let error = client.await.unwrap().unwrap_err();
            assert_eq!(error.code, ErrorCode::Unavailable);
            assert_eq!(error.message, expected);
        }
        drop(listener);
        std::fs::remove_file(path).unwrap();
    }
}
