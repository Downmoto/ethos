//! Exercise the daemon, HTTP clients and the loopback Ollama transport together.

use super::*;
use std::sync::Barrier;

const WAIT: Duration = Duration::from_secs(5);
const INPUT: &str = r#"{"content":"hello"}"#;

fn wait_exit(owner: &mut Running) -> std::process::ExitStatus {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(status) = owner.0.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "daemon did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl TurnFixture {
    fn submit(&self, key: &str) -> (u16, serde_json::Value, String) {
        response_with_headers(
            self.port,
            "POST",
            &self.route,
            Some(&self.authorization),
            Some(INPUT),
            &[("Idempotency-Key", key)],
        )
    }

    fn accepted(&self, key: &str) -> String {
        let (code, body, headers) = self.submit(key);
        assert_eq!(code, 202, "{body}");
        header(&headers, "location").to_owned()
    }

    fn read(&self, path: &str) -> serde_json::Value {
        let (code, body) = get(self.port, path, Some(&self.authorization));
        assert_eq!(code, 200, "{body}");
        body
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(
            self.path
                .join("workspaces")
                .join(self.workspace_id.to_string())
                .join("workspace.sqlite"),
        )
        .unwrap()
    }

    fn receive_request(&self) -> TcpStream {
        self.provider.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + WAIT;
        let socket = loop {
            match self.provider.accept() {
                Ok((socket, _)) => break socket,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "provider received no request");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("{error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut reader = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
        }
        assert!(headers.starts_with("POST /api/chat "), "{headers}");
        let mut body = vec![0; header(&headers, "content-length").parse().unwrap()];
        reader.read_exact(&mut body).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["model"], "fixture");
        let mut socket = reader.into_inner();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        socket
    }

    fn assert_no_request(&self) {
        self.provider.set_nonblocking(true).unwrap();
        assert_eq!(
            self.provider.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    fn stop(self, mut daemon: Running) {
        assert!(invoke(&self.path, &["stop"]).status.success());
        assert!(wait_exit(&mut daemon).success());
        fs::remove_dir_all(self.path).unwrap();
    }
}

fn send_partial(socket: &mut TcpStream) {
    socket
        .write_all(b"{\"message\":{\"content\":\"partial\"},\"done\":false}\n")
        .unwrap();
}

fn finish(mut socket: TcpStream) {
    socket.write_all(b"{\"message\":{\"content\":\" end\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":10,\"eval_count\":3}\n").unwrap();
}

#[test]
fn racing_clients_have_one_winner_and_disconnect_does_not_cancel_generation() {
    let f = turn_fixture();
    let daemon = start_turn_daemon(&f.path);
    let barrier = Barrier::new(2);
    let submit = |key| {
        barrier.wait();
        f.submit(key)
    };
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| submit("a"));
        let b = submit("b");
        (a.join().unwrap(), b)
    });
    let (winner, loser) = if a.0 == 202 { (a, b) } else { (b, a) };
    assert_eq!((winner.0, loser.0), (202, 409));
    assert_eq!(loser.1["error"]["code"], "session_busy");
    let location = header(&winner.2, "location");
    let events = format!("{location}/events");
    let mut provider = f.receive_request();
    let mut reader = open_events(&f, &events, None);
    send_partial(&mut provider);
    let (id, _, payload) = std::iter::from_fn(|| read_frame(&mut reader))
        .find(|(_, kind, _)| kind == "assistant_delta")
        .unwrap();
    assert_eq!(payload["text"], "partial");
    // Check the commit through a separate SQLite connection as soon as SSE delivers it.
    let saved:String = f.db().query_row("SELECT json_extract(payload_json,'$.text') FROM session_events WHERE session_id=?1 AND sequence=?2",
        rusqlite::params![f.session.to_string(),id],|r|r.get(0)).unwrap();
    assert_eq!(saved, "partial");
    drop(reader);
    finish(provider);
    let mut resumed = open_events(&f, &events, Some(id));
    let tail: Vec<_> = std::iter::from_fn(|| read_frame(&mut resumed)).collect();
    assert_eq!(tail.last().unwrap().2["state"], "completed");
    let status = f.read(location);
    assert_eq!(status["output"], "partial end");
    assert_eq!(status["output_tokens"], 3);
    assert_eq!(f.read("/v1/usage")["requests"], 1);
    f.assert_no_request();
    f.stop(daemon);
}

#[test]
fn crash_before_submission_recovers_without_sending() {
    let f = turn_fixture();
    let mut daemon = start_turn_daemon_with(
        &f.path,
        Command::new(env!("CARGO_BIN_EXE_ethos")).env("ETHOS_TEST_FAULT", "exit_before_provider"),
    );
    // The daemon can exit before the HTTP acceptance reaches the caller.
    let mut client = TcpStream::connect(("127.0.0.1", f.port)).unwrap();
    write!(client,"POST {} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {}\r\nIdempotency-Key: first\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{INPUT}",f.route,f.authorization,INPUT.len()).unwrap();
    assert_eq!(wait_exit(&mut daemon).code(), Some(86));
    drop(client);
    let restarted = start_turn_daemon(&f.path);
    let location = f.accepted("first");
    let status = f.read(&location);
    assert_eq!(status["state"], "interrupted");
    assert_eq!(status["terminal_cause"], "restart");
    assert_eq!(f.read("/v1/usage")["requests"], 0);
    f.assert_no_request();
    f.stop(restarted);
}

#[test]
fn crash_after_submission_preserves_partial_output_and_unknown_usage() {
    let f = turn_fixture();
    let mut daemon = start_turn_daemon(&f.path);
    let location = f.accepted("first");
    let mut provider = f.receive_request();
    send_partial(&mut provider);
    let mut reader = open_events(&f, &format!("{location}/events"), None);
    assert!(
        std::iter::from_fn(|| read_frame(&mut reader))
            .any(|(_, kind, _)| kind == "assistant_delta")
    );
    daemon.0.kill().unwrap();
    wait_exit(&mut daemon);
    drop(reader);
    drop(provider);
    let restarted = start_turn_daemon(&f.path);
    assert_eq!(f.accepted("first"), location);
    let status = f.read(&location);
    assert_eq!(status["state"], "interrupted");
    assert_eq!(status["output"], "partial");
    let usage = f.read("/v1/usage/requests");
    assert_eq!(usage["items"].as_array().unwrap().len(), 1);
    let attempt = &usage["items"][0];
    assert_eq!(attempt["state"], "unknown");
    assert_eq!(attempt["missing_usage"], true);
    assert_eq!(attempt["output_tokens_estimate"], 2);
    f.assert_no_request();
    f.stop(restarted);
}

#[test]
fn premature_provider_eof_keeps_partial_output_and_releases_the_session() {
    let f = turn_fixture();
    let daemon = start_turn_daemon(&f.path);
    let location = f.accepted("first");
    let mut provider = f.receive_request();
    send_partial(&mut provider);
    drop(provider);
    let mut reader = open_events(&f, &format!("{location}/events"), None);
    let frames: Vec<_> = std::iter::from_fn(|| read_frame(&mut reader)).collect();
    assert_eq!(frames.last().unwrap().2["state"], "failed");
    assert!(!frames.iter().any(|(_, kind, _)| kind == "assistant_final"));
    let status = f.read(&location);
    assert_eq!(status["output"], "partial");
    assert!(status["terminal_cause"].is_string());
    assert!(status["output_tokens"].is_null());
    let second = f.accepted("second");
    finish(f.receive_request());
    let mut reader = open_events(&f, &format!("{second}/events"), None);
    assert_eq!(
        std::iter::from_fn(|| read_frame(&mut reader))
            .last()
            .unwrap()
            .2["state"],
        "completed"
    );
    f.stop(daemon);
}

#[test]
fn shutdown_closes_subscribers_then_drains_the_admitted_request() {
    let f = turn_fixture();
    let mut daemon = start_turn_daemon(&f.path);
    let location = f.accepted("first");
    let provider = f.receive_request();
    let mut reader = open_events(&f, &format!("{location}/events"), None);
    assert!(read_frame(&mut reader).is_some());
    terminate(&daemon);
    // Wait for API shutdown before allowing the provider to complete.
    while let Some((_, _, payload)) = read_frame(&mut reader) {
        assert_ne!(payload["state"], "interrupted");
    }
    drop(reader);
    finish(provider);
    assert!(wait_exit(&mut daemon).success());
    assert!(
        ethos_core::state::inspect(&f.path.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    let restarted = start_turn_daemon(&f.path);
    let status = f.read(&location);
    assert_eq!(status["state"], "completed");
    assert_eq!(status["output"], " end");
    assert_eq!(status["input_tokens"], 10);
    f.assert_no_request();
    f.stop(restarted);
}

fn stalled_shutdown(block_commit: bool) {
    let f = turn_fixture();
    let config = f.path.join("config.toml");
    let contents = fs::read_to_string(&config).unwrap();
    fs::write(
        config,
        contents.replace("grace_seconds = 30", "grace_seconds = 1"),
    )
    .unwrap();
    let mut daemon = start_turn_daemon(&f.path);
    let location = f.accepted("first");
    let mut provider = f.receive_request();
    send_partial(&mut provider);
    let mut reader = open_events(&f, &format!("{location}/events"), None);
    assert!(
        std::iter::from_fn(|| read_frame(&mut reader))
            .any(|(_, kind, _)| kind == "assistant_delta")
    );
    let db = f.db();
    if block_commit {
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
    }
    terminate(&daemon);
    let exit = wait_exit(&mut daemon);
    drop(reader);
    drop(provider);
    drop(db);
    assert_eq!(exit.code(), Some(if block_commit { 4 } else { 0 }));
    assert_eq!(
        ethos_core::state::inspect(&f.path.join("state.sqlite"))
            .unwrap()
            .clean_shutdown,
        !block_commit
    );
    let restarted = start_turn_daemon(&f.path);
    let status = f.read(&location);
    assert_eq!(status["state"], "interrupted");
    assert_eq!(
        status["terminal_cause"],
        if block_commit {
            "restart"
        } else {
            "interrupted"
        }
    );
    assert_eq!(status["output"], "partial");
    assert_eq!(f.read("/v1/usage/requests")["items"][0]["state"], "unknown");
    f.assert_no_request();
    f.stop(restarted);
}

#[test]
fn stalled_provider_is_interrupted_before_the_shutdown_deadline() {
    stalled_shutdown(false);
}

#[test]
fn blocked_interruption_commit_expires_dirty_and_recovers_on_restart() {
    stalled_shutdown(true);
}
