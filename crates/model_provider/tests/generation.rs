use model_provider::{
    ErrorCode,
    generation::{
        FinishReason, FunctionCall, FunctionTool, GenerationEvent, Message, ModelRequest, Usage,
    },
    provider::{Generation, OllamaProvider, OpenAiProvider, Provider},
};
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};

fn request() -> ModelRequest {
    ModelRequest {
        model: "namespace/model:tag".into(),
        messages: vec![Message::User("Hello".into())],
        temperature: None,
        max_output_tokens: Some(32),
        tools: Vec::new(),
    }
}

fn provider(address: SocketAddr, openai: bool, timeout_seconds: u32) -> Provider {
    let base_url = format!("http://{address}/proxy%20prefix/v1/");
    if openai {
        Provider::OpenAi(OpenAiProvider {
            base_url,
            timeout_seconds,
            ..Default::default()
        })
    } else {
        Provider::Ollama(OllamaProvider {
            base_url,
            timeout_seconds,
            ..Default::default()
        })
    }
}

async fn read_request(socket: &mut TcpStream) -> (String, Vec<u8>) {
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        headers.push(socket.read_u8().await.unwrap());
        assert!(headers.len() < 8192);
    }
    let headers = String::from_utf8(headers).unwrap();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap();
    let mut body = vec![0; content_length];
    socket.read_exact(&mut body).await.unwrap();
    (headers, body)
}

async fn serve(
    status: &'static str,
    content_type: &'static str,
    chunks: Vec<Vec<u8>>,
) -> (SocketAddr, JoinHandle<(String, Vec<u8>)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        socket.write_all(format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        ).as_bytes()).await.unwrap();
        for chunk in chunks {
            let mut wire = format!("{:x}\r\n", chunk.len()).into_bytes();
            wire.extend(chunk);
            wire.extend_from_slice(b"\r\n");
            if socket.write_all(&wire).await.is_err() {
                return request;
            }
        }
        let _ = socket.write_all(b"0\r\n\r\n").await;
        request
    });
    (address, task)
}

async fn events(stream: &mut Generation) -> Vec<GenerationEvent> {
    let mut received = Vec::new();
    while let Some(event) = stream.next_event().await.unwrap() {
        received.push(event);
    }
    received
}

const STOP: &[u8] = b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

#[tokio::test]
async fn sends_the_exact_prepared_body_for_each_provider_and_preserves_function_shapes() {
    for (openai, content_type, frame, path) in [
        (
            true,
            "text/event-stream; charset=utf-8",
            STOP,
            "/proxy%20prefix/v1/chat/completions",
        ),
        (
            false,
            "application/x-ndjson",
            b"{\"message\":{\"content\":\"\"},\"done\":true,\"done_reason\":\"stop\"}\n".as_slice(),
            "/proxy%20prefix/api/chat",
        ),
    ] {
        let (address, server) = serve("200 OK", content_type, vec![frame.to_vec()]).await;
        let provider = provider(address, openai, 5);
        let mut request = request();
        request.temperature = Some(0.25);
        request
            .messages
            .insert(0, Message::System("Be brief.".into()));
        request.messages.push(Message::Assistant {
            content: None,
            tool_calls: vec![FunctionCall {
                id: "call-1".into(),
                name: "lookup".into(),
                arguments: "{ \"q\": 1 }".into(),
            }],
        });
        request.messages.push(Message::Tool {
            call_id: "call-1".into(),
            content: "result".into(),
        });
        request.tools.push(FunctionTool {
            name: "lookup".into(),
            description: Some("Looks up a value.".into()),
            parameters: json!({"type":"object"}),
        });

        let prepared = provider.prepare_generation(&request).unwrap();
        let exact_body = prepared.body().to_vec();
        let mut stream = prepared
            .send(openai.then_some(b"fixture-key"))
            .await
            .unwrap();
        assert_eq!(
            events(&mut stream).await,
            [
                GenerationEvent::Finish(FinishReason::Stop),
                GenerationEvent::Done
            ]
        );

        let (headers, body) = server.await.unwrap();
        assert!(headers.starts_with(&format!("POST {path} HTTP/1.1")));
        assert_eq!(
            headers.contains("authorization: Bearer fixture-key"),
            openai
        );
        assert_eq!(body, exact_body);
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["model"], request.model);
        assert_eq!(body["stream"], true);
        let arguments = &body["messages"][2]["tool_calls"][0]["function"]["arguments"];
        if openai {
            assert_eq!(body["stream_options"]["include_usage"], true);
            assert_eq!(body["max_completion_tokens"], 32);
            assert_eq!(body["temperature"], 0.25);
            assert_eq!(arguments, "{ \"q\": 1 }");
        } else {
            assert_eq!(body["truncate"], false);
            assert_eq!(body["shift"], false);
            assert_eq!(body["options"]["num_predict"], 32);
            assert_eq!(body["options"]["temperature"], 0.25);
            assert_eq!(arguments, &json!({"q": 1}));
        }
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][3]["tool_call_id"], "call-1");
        assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
    }
}

#[tokio::test]
async fn reads_split_utf8_interleaved_functions_and_the_usage_trailer() {
    let mut body = "\u{feff}: heartbeat\r\n\r\ndata: {\"choices\":[\r\ndata: {\"index\":0,\"delta\":{\"content\":\"é\"}}]}\r\n\r\n".as_bytes().to_vec();
    for frame in [
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"lookup","arguments":"{ "}},{"index":1,"id":"b","function":{"name":"count","arguments":"["}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":" }"}},{"index":1,"function":{"arguments":"]"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":2},"completion_tokens_details":{"reasoning_tokens":1}}}"#,
        "[DONE]",
    ] {
        body.extend_from_slice(format!("data: {frame}\n\n").as_bytes());
    }
    let split = body.iter().position(|byte| *byte == 0xa9).unwrap();
    let (address, server) = serve(
        "200 OK",
        "text/event-stream",
        vec![body[..split].to_vec(), body[split..].to_vec()],
    )
    .await;
    let mut stream = provider(address, true, 5)
        .generate(&request(), Some(b"fixture-key"))
        .await
        .unwrap();
    let received = events(&mut stream).await;
    assert_eq!(received[0], GenerationEvent::Text("é".into()));
    let calls = received[1..5]
        .iter()
        .map(|event| {
            let GenerationEvent::ToolCall(call) = event else {
                panic!("expected function delta")
            };
            (
                call.index,
                call.id.as_deref(),
                call.name.as_deref(),
                call.arguments.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [
            (0, Some("a"), Some("lookup"), Some("{ ")),
            (1, Some("b"), Some("count"), Some("[")),
            (0, None, None, Some(" }")),
            (1, None, None, Some("]")),
        ]
    );
    assert_eq!(
        received[5..],
        [
            GenerationEvent::Finish(FinishReason::ToolCalls),
            GenerationEvent::Usage(Usage {
                input_tokens: 10,
                output_tokens: 3,
                cached_input_tokens: Some(2),
                reasoning_output_tokens: Some(1),
            }),
            GenerationEvent::Done,
        ]
    );
    server.await.unwrap();
}

#[tokio::test]
async fn incomplete_or_invalid_streams_preserve_partial_output_without_completing() {
    let partial = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n";
    for (suffix, expected, finish) in [
        (b"".as_slice(), ErrorCode::Interrupted, None),
        (b"data: [DONE]\n", ErrorCode::Interrupted, None),
        (b"data: [DONE]\n\n", ErrorCode::MalformedStream, None),
        (b"data: {secret}\n\n", ErrorCode::MalformedStream, None),
        (b"data: {\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"secret\"}}\n\ndata: [DONE]\n\n", ErrorCode::ContextOverflow, None),
        (b"data: {\"choices\":[{\"index\":0,\"delta\":{\"audio\":{}}}]}\n\n", ErrorCode::MalformedStream, None),
        (b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n", ErrorCode::Interrupted, Some(FinishReason::Length)),
    ] {
        let body = [partial.as_slice(), suffix].concat();
        let (address, server) = serve("200 OK", "text/event-stream", vec![body]).await;
        let mut stream = provider(address, true, 5).generate(&request(), Some(b"fixture-key")).await.unwrap();
        assert_eq!(stream.next_event().await.unwrap(), Some(GenerationEvent::Text("partial".into())));
        if let Some(reason) = finish {
            assert_eq!(stream.next_event().await.unwrap(), Some(GenerationEvent::Finish(reason)));
        }
        let outcome = stream.next_event().await;
        let error = outcome.unwrap_err();
        assert_eq!(error.code, expected);
        assert!(!error.message.contains("secret"));
        assert!(stream.next_event().await.unwrap().is_none());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn classifies_http_errors_without_echoing_provider_bodies() {
    for (status, body, expected) in [
        ("401 Unauthorized", "secret", ErrorCode::Authentication),
        ("429 Too Many Requests", "secret", ErrorCode::RateLimit),
        ("503 Unavailable", "secret", ErrorCode::Unavailable),
        (
            "404 Not Found",
            r#"{"error":{"type":"not_found_error","message":"secret"}}"#,
            ErrorCode::ModelNotFound,
        ),
        (
            "400 Bad Request",
            r#"{"error":{"code":"context_length_exceeded","message":"secret"}}"#,
            ErrorCode::ContextOverflow,
        ),
        ("400 Bad Request", "secret", ErrorCode::InvalidRequest),
        ("200 OK", "secret", ErrorCode::MalformedStream),
    ] {
        let (address, server) =
            serve(status, "application/json", vec![body.as_bytes().to_vec()]).await;
        let Err(error) = provider(address, true, 5)
            .generate(&request(), Some(b"fixture-key"))
            .await
        else {
            panic!("expected provider failure");
        };
        assert_eq!(error.code, expected);
        assert!(!error.message.contains("secret"));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn a_stalled_stream_times_out_and_dropping_a_stream_disconnects() {
    for cancel in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
            ).await.unwrap();
            let mut byte = [0];
            assert_eq!(socket.read(&mut byte).await.unwrap(), 0);
        });
        let mut stream = provider(address, true, 1)
            .generate(&request(), Some(b"fixture-key"))
            .await
            .unwrap();
        if !cancel {
            assert_eq!(
                stream.next_event().await.unwrap_err().code,
                ErrorCode::Timeout
            );
        }
        drop(stream);
        timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn rejects_invalid_input_and_credentials_before_connecting() {
    let provider = provider("127.0.0.1:1".parse().unwrap(), true, 1);
    for credential in [None, Some(b"secret\n".as_slice())] {
        let Err(error) = provider.generate(&request(), credential).await else {
            panic!("expected credential validation failure");
        };
        assert_eq!(error.code, ErrorCode::Authentication);
        assert!(!error.message.contains("secret"));
    }
    let mut request = request();
    request.temperature = Some(f64::NAN);
    let Err(error) = provider.prepare_generation(&request) else {
        panic!("expected option validation failure");
    };
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn decodes_ollama_reasoning_text_tools_and_terminal_usage() {
    let body = concat!(
        r#"{"message":{"thinking":"réflexion","content":""},"done":false}"#, "\n",
        r#"{"message":{"content":"visible","tool_calls":[{"id":"a","function":{"index":0,"name":"lookup","arguments":{"q":1}}}]},"done":false}"#, "\n",
        r#"{"message":{"content":""},"done":true,"done_reason":"stop","prompt_eval_count":8,"eval_count":3}"#, "\n",
    ).as_bytes();
    let split = body.iter().position(|byte| *byte == 0xa9).unwrap();
    let (address, server) = serve(
        "200 OK",
        "application/x-ndjson",
        vec![body[..split].to_vec(), body[split..].to_vec()],
    )
    .await;
    let mut stream = provider(address, false, 5)
        .generate(&request(), None)
        .await
        .unwrap();
    assert_eq!(
        events(&mut stream).await,
        [
            GenerationEvent::Reasoning("réflexion".into()),
            GenerationEvent::Text("visible".into()),
            GenerationEvent::ToolCall(model_provider::generation::FunctionDelta {
                index: 0,
                id: Some("a".into()),
                name: Some("lookup".into()),
                arguments: Some(r#"{"q":1}"#.into())
            }),
            GenerationEvent::Finish(FinishReason::Stop),
            GenerationEvent::Usage(Usage {
                input_tokens: 8,
                output_tokens: 3,
                cached_input_tokens: None,
                reasoning_output_tokens: None,
            }),
            GenerationEvent::Done,
        ]
    );
    server.await.unwrap();
}

#[tokio::test]
async fn ollama_reports_overflow_and_requires_a_complete_terminal_frame() {
    const ERROR: &[u8] = b"{\"error\":\"input length exceeds maximum context length: private\"}\n";
    let mut request = request();
    request.messages.extend([
        Message::Assistant {
            content: Some("Earlier reply".into()),
            tool_calls: Vec::new(),
        },
        Message::User("New request".into()),
    ]);
    let (address, server) =
        serve("400 Bad Request", "application/json", vec![ERROR.to_vec()]).await;
    let Err(error) = provider(address, false, 5).generate(&request, None).await else {
        panic!("expected overflow");
    };
    assert_eq!(error.code, ErrorCode::ContextOverflow);
    assert!(!error.message.contains("private"));
    let (_, body) = server.await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["truncate"], false);
    assert_eq!(body["messages"].as_array().unwrap().len(), 3);

    for (suffix, expected) in [
        (ERROR, ErrorCode::ContextOverflow),
        (b"".as_slice(), ErrorCode::Interrupted),
        (b"{invalid}\n".as_slice(), ErrorCode::MalformedStream),
    ] {
        let body = [
            b"{\"message\":{\"content\":\"partial\"},\"done\":false}\n".as_slice(),
            suffix,
        ]
        .concat();
        let (address, server) = serve("200 OK", "application/x-ndjson", vec![body]).await;
        let mut stream = provider(address, false, 5)
            .generate(&request, None)
            .await
            .unwrap();
        assert_eq!(
            stream.next_event().await.unwrap(),
            Some(GenerationEvent::Text("partial".into()))
        );
        assert_eq!(stream.next_event().await.unwrap_err().code, expected);
        assert!(stream.next_event().await.unwrap().is_none());
        server.await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires ETHOS_TEST_OLLAMA_MODEL and ETHOS_TEST_OLLAMA_CONTEXT_TOKENS"]
async fn live_ollama_rejects_oversized_history() {
    let mut request = request();
    request.model = std::env::var("ETHOS_TEST_OLLAMA_MODEL").unwrap();
    let window: usize = std::env::var("ETHOS_TEST_OLLAMA_CONTEXT_TOKENS")
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=262144).contains(&window));
    request.messages = vec![
        Message::User(" hello world".repeat(window)),
        Message::Assistant {
            content: Some("Acknowledged".into()),
            tool_calls: Vec::new(),
        },
        Message::User("Reply with the word hello.".into()),
    ];
    let provider = Provider::Ollama(Default::default());
    let error = match provider.generate(&request, None).await {
        Err(error) => error,
        Ok(mut stream) => loop {
            match stream.next_event().await {
                Err(error) => break error,
                Ok(Some(GenerationEvent::Done) | None) => panic!("oversized history completed"),
                Ok(Some(_)) => (),
            }
        },
    };
    assert_eq!(error.code, ErrorCode::ContextOverflow);
}

#[tokio::test]
#[ignore = "requires ETHOS_TEST_OPENAI_MODEL and OPENAI_API_KEY to make a live request"]
async fn live_openai_contract() {
    let model = std::env::var("ETHOS_TEST_OPENAI_MODEL").unwrap();
    let key = std::env::var("OPENAI_API_KEY").unwrap();
    verify_live(
        Provider::OpenAi(Default::default()),
        model,
        Some(key.as_bytes()),
    )
    .await;
}

#[tokio::test]
#[ignore = "requires ETHOS_TEST_OLLAMA_MODEL running on the default loopback address"]
async fn live_ollama_contract() {
    let model = std::env::var("ETHOS_TEST_OLLAMA_MODEL").unwrap();
    verify_live(Provider::Ollama(Default::default()), model, None).await;
}

async fn verify_live(provider: Provider, model: String, credential: Option<&[u8]>) {
    let mut request = request();
    request.model = model;
    request.messages = vec![Message::User("Reply with the word hello.".into())];
    request.max_output_tokens = Some(256);
    let mut stream = provider.generate(&request, credential).await.unwrap();
    let received = events(&mut stream).await;
    assert_eq!(received.last(), Some(&GenerationEvent::Done));
    assert!(
        received
            .iter()
            .any(|event| matches!(event, GenerationEvent::Text(text) if !text.trim().is_empty()))
    );
    assert!(
        received
            .iter()
            .any(|event| matches!(event, GenerationEvent::Finish(_)))
    );
}

// Ordinary text counts from Python tiktoken 0.14.0 and Hugging Face
// tokenizers 0.22.2 with the Qwen3-4B vocabulary and GGUF Unicode handling.
// These fixtures exclude provider framing, which the live tests measure.
const PROMPTS: [(&str, u64, u64); 5] = [
    ("What is 6 × 7?", 8, 8),
    ("こんにちは、世界！", 4, 4),
    ("fn add(x: u32) -> u32 { x + 1 }", 16, 18),
    ("Hello 🦫 café", 5, 5),
    ("Give a short recap.", 5, 5),
];

#[test]
fn independent_text_samples_match_both_reference_tokenisers() {
    use model_provider::tokens::ChatTokenizer::{Gpt54Mini, Qwen3Ollama};
    let long = "\r\n\t    let café = \"e\u{301}\"; 👩🏽\u{200d}💻\n".repeat(128);
    for (text, mini, qwen) in PROMPTS.into_iter().chain([
        ("Answer briefly.", 3, 3),
        ("OK", 1, 1),
        ("لا تغيّر هذا النص.", 6, 9),
        (long.as_str(), 2049, 2048),
    ]) {
        assert_eq!(Gpt54Mini.count_text(text), mini);
        assert_eq!(Qwen3Ollama.count_text(text), qwen);
    }
}

#[tokio::test]
#[ignore = "requires the verified qwen3:4b model on local Ollama"]
async fn live_ollama_qwen3_estimates() {
    let port = std::env::var("ETHOS_TEST_OLLAMA_PORT")
        .map(|p| p.parse::<u16>().unwrap())
        .unwrap_or(11434);
    let ollama = OllamaProvider {
        base_url: format!("http://127.0.0.1:{port}/v1"),
        ..Default::default()
    };
    let model = "qwen3:4b";
    let metadata = ollama
        .discover_until(
            model,
            None,
            std::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
    let provider = Provider::Ollama(ollama);
    let tokenizer = provider
        .chat_tokenizer(model, Some(&metadata))
        .expect("unknown GGUF or chat template");
    check_input_estimates(provider, model, tokenizer, None).await;
}

#[tokio::test]
#[ignore = "makes six paid GPT-5.4 mini requests using OPENAI_API_KEY"]
async fn live_openai_mini_estimates() {
    let key = std::env::var("OPENAI_API_KEY").unwrap();
    let provider = Provider::OpenAi(Default::default());
    let model = "gpt-5.4-mini";
    let tokenizer = provider.chat_tokenizer(model, None).unwrap();
    check_input_estimates(provider, model, tokenizer, Some(key.as_bytes())).await;
}

async fn check_input_estimates(
    provider: Provider,
    model: &str,
    tokenizer: model_provider::tokens::ChatTokenizer,
    credential: Option<&[u8]>,
) {
    let mut request = ModelRequest {
        model: model.into(),
        messages: vec![Message::System("Answer briefly.".into())],
        max_output_tokens: Some(1),
        ..request()
    };
    let mut estimate = tokenizer.request_overhead() + tokenizer.estimate_message("Answer briefly.");
    for (index, (text, _, _)) in PROMPTS.into_iter().cycle().take(40).enumerate() {
        request.messages.push(Message::User(text.into()));
        estimate += tokenizer.estimate_message(text);
        // Sample the short prefixes and the long history without sending
        // every intermediate turn. Use fixed replies for reproducibility.
        if index < PROMPTS.len() || index == 39 {
            let mut stream = provider.generate(&request, credential).await.unwrap();
            let received = events(&mut stream).await;
            assert_eq!(received.last(), Some(&GenerationEvent::Done));
            let actual = received
                .into_iter()
                .find_map(|event| match event {
                    GenerationEvent::Usage(usage) => Some(usage.input_tokens),
                    _ => None,
                })
                .expect("missing prompt usage");
            eprintln!("turn {} estimated {estimate}, observed {actual}", index + 1);
            assert!(estimate.abs_diff(actual) <= 5.max(actual / 10));
        }
        request.messages.push(Message::Assistant {
            content: Some("OK".into()),
            tool_calls: vec![],
        });
        estimate += tokenizer.estimate_message("OK");
    }
}
