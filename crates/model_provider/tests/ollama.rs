use model_provider::{
    ErrorCode,
    provider::{OllamaProvider, Provider},
};
use std::time::{Duration, Instant};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

const DISCOVERY_BUDGET: Duration = Duration::from_secs(10);

const SHOW: &str = r#"{"model_info":{"general.architecture":"llama","llama.context_length":131072},"parameters":"num_ctx 8192","capabilities":["completion"]}"#;

fn response(status: u16, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

async fn server(
    prefix: &str,
    responses: Vec<Vec<u8>>,
) -> (Provider, JoinHandle<Vec<(String, Vec<u8>)>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = Provider::Ollama(OllamaProvider {
        base_url: format!("http://{}{prefix}", listener.local_addr().unwrap()),
        ..Default::default()
    });
    let serving = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                header.push(socket.read_u8().await.unwrap());
                assert!(header.len() < 32768);
            }
            let header = String::from_utf8(header).unwrap().to_ascii_lowercase();
            let length = header
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map(|value| value.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            let mut body = vec![0; length];
            socket.read_exact(&mut body).await.unwrap();
            requests.push((header, body));
            // A size rejection may close the socket before the write finishes.
            let _ = socket.write_all(&response).await;
        }
        requests
    });
    (provider, serving)
}

#[tokio::test]
async fn discovery_preserves_names_authentication_and_proxy_prefixes() {
    for (prefix, expected, credential) in [
        ("/v1", "", None),
        (
            "/proxy/ollama/v1/",
            "/proxy/ollama",
            Some(b"fixture-token".as_slice()),
        ),
    ] {
        let (provider, serving) = server(prefix, vec![response(200, SHOW), response(200, r#"{"models":[{"name":"Namespace/model:tag","model":"Namespace/model:tag","context_length":4096}]}"#)]).await;
        let metadata = provider
            .discovery()
            .unwrap()
            .discover_until(
                "Namespace/model:tag",
                credential,
                Instant::now() + DISCOVERY_BUDGET,
            )
            .await
            .unwrap();
        assert_eq!(metadata.model, "Namespace/model:tag");
        assert_eq!(metadata.native_context_tokens, Some(131072));
        assert_eq!(metadata.configured_context_tokens, Some(8192));
        assert_eq!(metadata.observed_context_tokens, Some(4096));
        let requests = serving.await.unwrap();
        assert!(
            requests[0]
                .0
                .starts_with(&format!("post {expected}/api/show http/1.1\r\n"))
        );
        assert!(
            requests[1]
                .0
                .starts_with(&format!("get {expected}/api/ps http/1.1\r\n"))
        );
        let body: serde_json::Value = serde_json::from_slice(&requests[0].1).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"model":"Namespace/model:tag","verbose":false})
        );
        for (header, _) in requests {
            assert_eq!(
                header.contains("authorization: bearer fixture-token\r\n"),
                credential.is_some()
            );
            assert!(!header.contains("cookie:"));
        }
    }
}

#[tokio::test]
async fn unavailable_or_invalid_running_model_data_keeps_native_metadata() {
    for observation in [
        response(404, "secret"),
        response(200, r#"{"models":[{"name":"model","context_length":0}]}"#),
        response(
            200,
            r#"{"models":[{"name":"model:latest","context_length":4096}]}"#,
        ),
    ] {
        let (provider, serving) = server("", vec![response(200, SHOW), observation]).await;
        let metadata = provider
            .discovery()
            .unwrap()
            .discover_until("model", None, Instant::now() + DISCOVERY_BUDGET)
            .await
            .unwrap();
        assert_eq!(metadata.native_context_tokens, Some(131072));
        assert_eq!(metadata.observed_context_tokens, None);
        serving.await.unwrap();
    }
}

#[tokio::test]
async fn rejects_missing_models_redirects_and_oversized_documents_without_echoing_data() {
    for reply in [
        response(404, "secret"),
        response(200, r#"{"error":"secret"}"#),
        b"HTTP/1.1 200 OK\r\nContent-Length: 2097153\r\n\r\n".to_vec(),
        [
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".as_slice(),
            &vec![b' '; 2 * 1024 * 1024 + 1],
        ]
        .concat(),
    ] {
        let (provider, serving) = server("/v1", vec![reply]).await;
        let error = provider
            .discovery()
            .unwrap()
            .discover_until(
                "model",
                Some(b"fixture-token"),
                Instant::now() + DISCOVERY_BUDGET,
            )
            .await
            .unwrap_err();
        assert!(!error.message.contains("secret"));
        serving.await.unwrap();
    }
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect = format!(
        "HTTP/1.1 302 Found\r\nLocation: http://{}/secret\r\nContent-Length: 0\r\n\r\n",
        target.local_addr().unwrap()
    );
    let (provider, serving) = server("/v1", vec![redirect.into_bytes()]).await;
    assert_eq!(
        provider
            .discovery()
            .unwrap()
            .discover_until(
                "model",
                Some(b"fixture-token"),
                Instant::now() + DISCOVERY_BUDGET
            )
            .await
            .unwrap_err()
            .code,
        ErrorCode::MetadataUnavailable
    );
    serving.await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), target.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn bounds_slow_discovery_and_redacts_invalid_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = Provider::Ollama(OllamaProvider {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        timeout_seconds: 1,
        ..Default::default()
    });
    let serving = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 4096];
        assert!(socket.read(&mut buffer).await.unwrap() > 0);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n")
            .await
            .unwrap();
        std::future::pending::<()>().await;
    });
    assert_eq!(
        provider
            .discovery()
            .unwrap()
            .discover_until("model", None, Instant::now() + DISCOVERY_BUDGET)
            .await
            .unwrap_err()
            .code,
        ErrorCode::MetadataUnavailable
    );
    serving.abort();
    let _ = serving.await;
    let error = provider
        .discovery()
        .unwrap()
        .discover_until(
            "model",
            Some(b"secret\xff"),
            Instant::now() + DISCOVERY_BUDGET,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidConfig);
    assert!(!error.message.contains("secret"));
}

#[tokio::test]
async fn a_stalled_optional_observation_preserves_show_at_the_shared_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = Provider::Ollama(OllamaProvider {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        ..Default::default()
    });
    let serving = tokio::spawn(async move {
        let (mut show, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 4096];
        assert!(show.read(&mut buffer).await.unwrap() > 0);
        show.write_all(&response(200, SHOW)).await.unwrap();
        drop(show);
        let (mut ps, _) = listener.accept().await.unwrap();
        let read = ps.read(&mut buffer).await.unwrap();
        assert!(buffer[..read].starts_with(b"GET /api/ps "));
        assert_eq!(ps.read(&mut buffer).await.unwrap(), 0);
    });
    let model = provider
        .discovery()
        .unwrap()
        .discover_until("model", None, Instant::now() + Duration::from_millis(750))
        .await
        .unwrap();
    assert_eq!(model.native_context_tokens, Some(131072));
    assert_eq!(model.configured_context_tokens, Some(8192));
    assert_eq!(model.observed_context_tokens, None);
    tokio::time::timeout(Duration::from_secs(2), serving)
        .await
        .unwrap()
        .unwrap();
}
