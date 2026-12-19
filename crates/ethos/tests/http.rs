use ethos_domain::workspace::{
    WorkspaceId, agent::AgentSpec, owner::WorkspaceOwner, session::SessionId,
};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "support/network.rs"]
mod network;

#[path = "http/turn_lifecycle.rs"]
mod turn_lifecycle;

fn home() -> std::path::PathBuf {
    static NEXT_HOME: AtomicUsize = AtomicUsize::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = NEXT_HOME.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("eh-{}-{nonce:x}-{sequence:x}", std::process::id()))
}

fn invoke(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ethos"))
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .unwrap()
}

fn init(home: &Path) {
    let output = invoke(home, &["init"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// A crash leaves the socket path behind. The status CLI falls back to
// locking the home when no listener answers, racing the new daemon.
fn live_ready(home: &Path, deadline: Instant) -> bool {
    let mut stream = match UnixStream::connect(home.join("run/control.sock")) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            return false;
        }
        Err(error) => panic!("control socket connection failed: {error}"),
    };
    stream
        .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
        .unwrap();
    stream.write_all(br#"{"v":1,"op":"status"}"#).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let response: serde_json::Value = serde_json::from_reader(stream).unwrap();
    response["result"]["Ok"]["ready"] == true
}

fn wait_ready(home: &Path, owner: &mut Running) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = owner.0.try_wait().unwrap() {
            let mut stderr = String::new();
            owner
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            panic!("owner exited early: {status}: {stderr}");
        }
        if live_ready(home, deadline) {
            return;
        }
        assert!(Instant::now() < deadline, "owner did not become ready");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn response(
    port: u16,
    method: &str,
    path: &str,
    authorization: Option<&str>,
) -> (u16, serde_json::Value, String) {
    response_with_body(port, method, path, authorization, None)
}

fn response_with_body(
    port: u16,
    method: &str,
    path: &str,
    authorization: Option<&str>,
    body: Option<&str>,
) -> (u16, serde_json::Value, String) {
    response_with_precondition(port, method, path, authorization, body, None)
}

fn response_with_precondition(
    port: u16,
    method: &str,
    path: &str,
    authorization: Option<&str>,
    body: Option<&str>,
    if_match: Option<&str>,
) -> (u16, serde_json::Value, String) {
    let headers = if_match.map(|value| ("If-Match", value));
    response_with_headers(port, method, path, authorization, body, headers.as_slice())
}

fn response_with_headers(
    port: u16,
    method: &str,
    path: &str,
    authorization: Option<&str>,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> (u16, serde_json::Value, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n"
    )
    .unwrap();
    if method == "POST" || body.is_some() {
        write!(stream, "Content-Length: {}\r\n", body.unwrap_or("").len()).unwrap();
    }
    if body.is_some() {
        write!(stream, "Content-Type: application/json\r\n").unwrap();
    }
    if let Some(value) = authorization {
        write!(stream, "Authorization: {value}\r\n").unwrap();
    }
    for (name, value) in headers {
        write!(stream, "{name}: {value}\r\n").unwrap();
    }
    write!(stream, "\r\n").unwrap();
    if let Some(body) = body {
        stream.write_all(body.as_bytes()).unwrap();
    }
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let value = if status == 204 {
        assert!(body.is_empty());
        serde_json::Value::Null
    } else {
        serde_json::from_str(body).unwrap()
    };
    (status, value, head.to_owned())
}

fn header<'a>(headers: &'a str, name: &str) -> &'a str {
    headers
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then_some(value.trim())
        })
        .unwrap()
}

fn request(
    port: u16,
    method: &str,
    path: &str,
    authorization: Option<&str>,
) -> (u16, serde_json::Value) {
    let (status, body, _) = response(port, method, path, authorization);
    (status, body)
}

#[test]
fn workspace_get_checks_identity_and_isolation() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let token = String::from_utf8(token.stdout).unwrap();
    let authorization = format!("Bearer {}", token.trim());
    let root = path.join("workspaces");
    let good = WorkspaceOwner::create(&root, "Research").unwrap();
    let good_id = good.manifest().id;
    good.close().unwrap();
    let bad = WorkspaceOwner::create(&root, "Damaged").unwrap();
    let bad_id = bad.manifest().id;
    bad.close().unwrap();
    fs::write(
        root.join(bad_id.to_string()).join("workspace.toml"),
        "invalid",
    )
    .unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    for route in ["/v1/usage", "/v1/usage/requests"] {
        let (status, error) = get(port, route, Some(&authorization));
        assert_eq!(status, 503);
        assert_eq!(error["error"]["code"], "workspace_isolated");
        assert_eq!(
            get(
                port,
                &format!("{route}?workspace_id={good_id}"),
                Some(&authorization)
            )
            .0,
            200
        );
    }
    let (status, body, headers) = response(
        port,
        "GET",
        &format!("/v1/workspaces/{good_id}"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(body["id"], good_id.to_string());
    assert_eq!(body["name"], "Research");
    let etag = headers
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("etag:"))
        .unwrap()
        .split_once(':')
        .unwrap()
        .1
        .trim();
    assert_eq!(etag.len(), 66);
    assert!(etag.starts_with('"') && etag.ends_with('"'));
    assert!(etag[1..65].bytes().all(|byte| byte.is_ascii_hexdigit()));
    let (status, listed) = get(port, "/v1/workspaces", Some(&authorization));
    assert_eq!(status, 200);
    assert_eq!(listed["next_cursor"], serde_json::Value::Null);
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let mut ids = [good_id.to_string(), bad_id.to_string()];
    ids.sort();
    assert_eq!(items[0]["id"], ids[0]);
    assert_eq!(items[1]["id"], ids[1]);
    let available = items
        .iter()
        .find(|item| item["id"] == good_id.to_string())
        .unwrap();
    assert_eq!(available["name"], "Research");
    assert_eq!(available["status"], "available");
    let isolated = items
        .iter()
        .find(|item| item["id"] == bad_id.to_string())
        .unwrap();
    assert_eq!(isolated["name"], serde_json::Value::Null);
    assert_eq!(isolated["status"], "isolated");
    let (status, page) = get(
        port,
        &format!("/v1/workspaces?cursor={}", ids[0]),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["id"], ids[1]);
    assert_eq!(
        get(port, "/v1/workspaces?cursor=invalid", Some(&authorization)).0,
        400
    );
    assert_eq!(
        get(port, "/v1/workspaces?extra=1", Some(&authorization)).0,
        400
    );
    let (status, body) = get(
        port,
        &format!("/v1/workspaces/{bad_id}"),
        Some(&authorization),
    );
    assert_eq!(status, 503);
    assert_eq!(body["error"]["code"], "workspace_isolated");
    assert_eq!(
        get(port, "/v1/workspaces/invalid", Some(&authorization)).0,
        404
    );
    assert_eq!(
        get(
            port,
            "/v1/workspaces/00000000-0000-0000-0000-000000000000",
            Some(&authorization)
        )
        .0,
        404
    );
    assert_eq!(get(port, &format!("/v1/workspaces/{good_id}"), None).0, 401);
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn workspace_list_pages_after_one_hundred_items() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    for index in 0..101 {
        WorkspaceOwner::create(&path.join("workspaces"), &format!("Workspace {index}"))
            .unwrap()
            .close()
            .unwrap();
    }
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);
    let (status, first) = get(port, "/v1/workspaces", Some(&authorization));
    assert_eq!(status, 200);
    assert_eq!(first["items"].as_array().unwrap().len(), 100);
    let cursor = first["next_cursor"].as_str().unwrap();
    assert_eq!(cursor, first["items"][99]["id"]);
    let (status, second) = get(
        port,
        &format!("/v1/workspaces?cursor={cursor}"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert!(second["items"][0]["id"].as_str().unwrap() > cursor);
    assert_eq!(second["next_cursor"], serde_json::Value::Null);
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn workspace_create_and_rename_survive_restart() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    let (status, created, headers) = response_with_body(
        port,
        "POST",
        "/v1/workspaces",
        Some(&authorization),
        Some(r#"{"name":"Research"}"#),
    );
    assert_eq!(status, 201);
    let workspace_id = created["id"].as_str().unwrap();
    let route = format!("/v1/workspaces/{workspace_id}");
    assert_eq!(header(&headers, "location"), route);
    let initial_revision = header(&headers, "etag").to_owned();
    assert_eq!(created["name"], "Research");
    assert_eq!(get(port, &route, Some(&authorization)).1, created);
    assert_eq!(
        response_with_body(
            port,
            "POST",
            "/v1/workspaces",
            None,
            Some(r#"{"name":"Nope"}"#)
        )
        .0,
        401
    );
    assert_eq!(
        response_with_body(
            port,
            "POST",
            "/v1/workspaces",
            Some(&authorization),
            Some(r#"{"name":"","id":"client"}"#)
        )
        .0,
        400
    );
    assert_eq!(
        response_with_body(
            port,
            "POST",
            "/v1/workspaces",
            Some(&authorization),
            Some(r#"{"name":""}"#)
        )
        .0,
        422
    );
    let rename = r#"{"name":"Updated"}"#;
    assert_eq!(
        response_with_body(port, "PATCH", &route, Some(&authorization), Some(rename)).0,
        428
    );
    assert_eq!(
        response_with_precondition(
            port,
            "PATCH",
            &route,
            Some(&authorization),
            Some(rename),
            Some("wrong")
        )
        .0,
        400
    );
    let (status, updated, headers) = response_with_precondition(
        port,
        "PATCH",
        &route,
        Some(&authorization),
        Some(rename),
        Some(&initial_revision),
    );
    assert_eq!(status, 200);
    assert_eq!(updated["id"], workspace_id);
    assert_eq!(updated["name"], "Updated");
    assert_ne!(header(&headers, "etag"), initial_revision);
    let (status, error, _) = response_with_precondition(
        port,
        "PATCH",
        &route,
        Some(&authorization),
        Some(rename),
        Some(&initial_revision),
    );
    assert_eq!(status, 412);
    assert_eq!(error["error"]["code"], "stale_revision");
    assert_eq!(get(port, &route, Some(&authorization)).1["name"], "Updated");
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());

    let mut restarted = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut restarted);
    assert_eq!(get(port, &route, Some(&authorization)).1["name"], "Updated");
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(restarted.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn another_client_reads_project_and_session_after_reconnect() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    let (status, workspace, _) = response_with_body(
        port,
        "POST",
        "/v1/workspaces",
        Some(&authorization),
        Some(r#"{"name":"Research"}"#),
    );
    assert_eq!(status, 201);
    let workspace_id = workspace["id"].as_str().unwrap();
    let project_route = format!("/v1/workspaces/{workspace_id}/projects");
    let (status, project, _) = response_with_body(
        port,
        "POST",
        &project_route,
        Some(&authorization),
        Some(r#"{"name":"Notes"}"#),
    );
    assert_eq!(status, 201);
    let agent_route = format!("/v1/workspaces/{workspace_id}/agents");
    let (status, agent, _) = response_with_body(
        port,
        "POST",
        &agent_route,
        Some(&authorization),
        Some(r#"{"name":"Assistant","model":"openai/model","options":{},"capabilities":[]}"#),
    );
    assert_eq!(status, 201);
    let session_route = format!("/v1/workspaces/{workspace_id}/sessions");
    let input = format!(
        r#"{{"agent_id":"{}","project_id":"{}"}}"#,
        agent["id"].as_str().unwrap(),
        project["id"].as_str().unwrap(),
    );
    let (status, session, _) = response_with_body(
        port,
        "POST",
        &session_route,
        Some(&authorization),
        Some(&input),
    );
    assert_eq!(status, 201);
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());

    let mut restarted = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut restarted);
    let project_id = project["id"].as_str().unwrap();
    let session_id = session["id"].as_str().unwrap();
    let (status, read_project) = get(
        port,
        &format!("{project_route}/{project_id}"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(read_project, project);
    let (status, read_session) = get(
        port,
        &format!("{session_route}/{session_id}"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(read_session, session);
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(restarted.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn project_get_is_scoped_to_its_workspace() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let root = path.join("workspaces");
    let mut first = WorkspaceOwner::create(&root, "First").unwrap();
    let first_id = first.manifest().id;
    let project = first.create_project("Research").unwrap();
    let project_id = project.id;
    first.close().unwrap();
    let second = WorkspaceOwner::create(&root, "Second").unwrap();
    let second_id = second.manifest().id;
    second.close().unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    let route = format!("/v1/workspaces/{first_id}/projects/{project_id}");
    let (status, body, headers) = response(port, "GET", &route, Some(&authorization));
    assert_eq!(status, 200);
    assert_eq!(body["id"], project_id.to_string());
    assert_eq!(body["workspace_id"], first_id.to_string());
    assert_eq!(body["name"], "Research");
    assert!(
        headers
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("etag: \""))
    );
    assert_eq!(get(port, &route, None).0, 401);
    assert_eq!(
        get(
            port,
            &format!("/v1/workspaces/{second_id}/projects/{project_id}"),
            Some(&authorization)
        )
        .0,
        404
    );
    assert_eq!(
        get(
            port,
            &format!("/v1/workspaces/{first_id}/projects/default"),
            Some(&authorization)
        )
        .0,
        404
    );
    assert_eq!(
        get(
            port,
            &format!("/v1/workspaces/{first_id}/projects/invalid"),
            Some(&authorization)
        )
        .0,
        404
    );
    fs::write(
        root.join(first_id.to_string())
            .join("projects")
            .join(project_id.to_string())
            .join("project.toml"),
        "invalid",
    )
    .unwrap();
    let (status, body) = get(port, &route, Some(&authorization));
    assert_eq!(status, 503);
    assert_eq!(body["error"]["code"], "project_unavailable");
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn project_list_pages_visible_projects() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let mut workspace = WorkspaceOwner::create(&path.join("workspaces"), "Research").unwrap();
    let workspace_id = workspace.manifest().id;
    for index in 0..101 {
        workspace
            .create_project(&format!("Project {index}"))
            .unwrap();
    }
    workspace.close().unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    let route = format!("/v1/workspaces/{workspace_id}/projects");
    assert_eq!(get(port, &route, None).0, 401);
    let (status, first) = get(port, &route, Some(&authorization));
    assert_eq!(status, 200);
    let items = first["items"].as_array().unwrap();
    assert_eq!(items.len(), 100);
    assert!(
        items
            .iter()
            .all(|item| item["workspace_id"] == workspace_id.to_string())
    );
    assert!(items.iter().all(|item| item["id"] != "default"));
    let cursor = first["next_cursor"].as_str().unwrap();
    assert_eq!(cursor, items[99]["id"]);
    let (status, second) = get(
        port,
        &format!("{route}?cursor={cursor}"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert!(second["items"][0]["id"].as_str().unwrap() > cursor);
    assert_eq!(second["next_cursor"], serde_json::Value::Null);
    assert_eq!(
        get(
            port,
            &format!("{route}?cursor=default"),
            Some(&authorization)
        )
        .0,
        400
    );
    assert_eq!(
        get(port, &format!("{route}?extra=1"), Some(&authorization)).0,
        400
    );
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn project_create_validates_json_and_admission() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let workspace = WorkspaceOwner::create(&path.join("workspaces"), "Research").unwrap();
    let workspace_id = workspace.manifest().id;
    workspace.close().unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    let route = format!("/v1/workspaces/{workspace_id}/projects");
    let (status, created, headers) = response_with_body(
        port,
        "POST",
        &route,
        Some(&authorization),
        Some(r#"{"name":"Notes"}"#),
    );
    assert_eq!(status, 201);
    assert_eq!(created["workspace_id"], workspace_id.to_string());
    assert_eq!(created["name"], "Notes");
    let project_id = created["id"].as_str().unwrap();
    assert!(
        headers
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("etag: \""))
    );
    assert!(
        headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case(&format!("location: {route}/{project_id}")))
    );
    assert_eq!(
        get(port, &format!("{route}/{project_id}"), Some(&authorization)).0,
        200
    );
    let project_route = format!("{route}/{project_id}");
    let revision = header(&headers, "etag").to_owned();
    let rename = r#"{"name":"Renamed"}"#;
    assert_eq!(
        response_with_body(
            port,
            "PATCH",
            &project_route,
            Some(&authorization),
            Some(rename)
        )
        .0,
        428
    );
    let (status, renamed, next_headers) = response_with_precondition(
        port,
        "PATCH",
        &project_route,
        Some(&authorization),
        Some(rename),
        Some(&revision),
    );
    assert_eq!(status, 200);
    assert_eq!(renamed["name"], "Renamed");
    assert_ne!(header(&next_headers, "etag"), revision);
    let (status, error, _) = response_with_precondition(
        port,
        "PATCH",
        &project_route,
        Some(&authorization),
        Some(rename),
        Some(&revision),
    );
    assert_eq!(status, 412);
    assert_eq!(error["error"]["code"], "stale_revision");
    assert_eq!(
        response_with_body(port, "POST", &route, None, Some(r#"{"name":"Nope"}"#)).0,
        401
    );
    for body in [r#"{"name":"Notes","id":"client"}"#, r#"{"name":"#] {
        let (status, result, _) =
            response_with_body(port, "POST", &route, Some(&authorization), Some(body));
        assert_eq!(status, 400);
        assert_eq!(result["error"]["code"], "invalid_json");
    }
    let (status, result, _) = response_with_body(
        port,
        "POST",
        &route,
        Some(&authorization),
        Some(r#"{"name":""}"#),
    );
    assert_eq!(status, 422);
    assert_eq!(result["error"]["code"], "invalid_request");
    let large = format!("{{\"name\":\"{}\"}}", "a".repeat(64 * 1024));
    let (status, result, _) =
        response_with_body(port, "POST", &route, Some(&authorization), Some(&large));
    assert_eq!(status, 413);
    assert_eq!(result["error"]["code"], "body_too_large");
    assert!(invoke(&path, &["maintenance", "enter"]).status.success());
    let (status, result, _) = response_with_body(
        port,
        "POST",
        &route,
        Some(&authorization),
        Some(r#"{"name":"Later"}"#),
    );
    assert_eq!(status, 503);
    assert_eq!(result["error"]["code"], "maintenance");
    assert_eq!(
        get(port, &format!("{route}/{project_id}"), Some(&authorization)).0,
        200
    );
    assert!(invoke(&path, &["maintenance", "leave"]).status.success());
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn agent_create_and_replace_require_valid_inputs_and_revision() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let workspace = WorkspaceOwner::create(&path.join("workspaces"), "Research").unwrap();
    let workspace_id = workspace.manifest().id;
    workspace.close().unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    let route = format!("/v1/workspaces/{workspace_id}/agents");
    let input = r#"{"name":"Assistant","model":"openai/model","options":{},"capabilities":[]}"#;
    let (status, created, headers) =
        response_with_body(port, "POST", &route, Some(&authorization), Some(input));
    assert_eq!(status, 201);
    let agent_id = created["id"].as_str().unwrap();
    let agent_route = format!("{route}/{agent_id}");
    assert_eq!(header(&headers, "location"), agent_route);
    let revision = header(&headers, "etag").to_owned();
    assert_eq!(get(port, &agent_route, Some(&authorization)).1, created);
    let replacement = r#"{"name":"Updated","model":"openai/next","options":{"instructions":"Use Canadian spelling.","temperature":0.5,"max_output_tokens":1024},"capabilities":[]}"#;
    assert_eq!(
        response_with_body(
            port,
            "PUT",
            &agent_route,
            Some(&authorization),
            Some(replacement)
        )
        .0,
        428
    );
    let (status, updated, next_headers) = response_with_precondition(
        port,
        "PUT",
        &agent_route,
        Some(&authorization),
        Some(replacement),
        Some(&revision),
    );
    assert_eq!(status, 200);
    assert_eq!(updated["id"], agent_id);
    assert_eq!(updated["name"], "Updated");
    assert_eq!(updated["model"], "openai/next");
    assert_eq!(updated["options"]["instructions"], "Use Canadian spelling.");
    assert_eq!(updated["options"]["temperature"], 0.5);
    assert_eq!(updated["options"]["max_output_tokens"], 1024);
    assert_eq!(get(port, &agent_route, Some(&authorization)).1, updated);
    assert_ne!(header(&next_headers, "etag"), revision);
    let (status, error, _) = response_with_precondition(
        port,
        "PUT",
        &agent_route,
        Some(&authorization),
        Some(replacement),
        Some(&revision),
    );
    assert_eq!(status, 412);
    assert_eq!(error["error"]["code"], "stale_revision");
    for invalid in [
        r#"{"name":"A","model":"openai/m","options":{"unknown":1},"capabilities":[]}"#,
        r#"{"name":"A","model":"openai/m","options":{},"capabilities":[],"id":"client"}"#,
        r#"{"name":"A","model":{"provider":"openai","name":"m"},"options":{},"capabilities":[]}"#,
    ] {
        assert_eq!(
            response_with_body(port, "POST", &route, Some(&authorization), Some(invalid)).0,
            400
        );
    }
    for invalid in [
        r#"{"name":"A","model":"unknown/m","options":{},"capabilities":[]}"#,
        r#"{"name":"A","model":"openai/","options":{},"capabilities":[]}"#,
        r#"{"name":"A","model":"openai/m","options":{},"capabilities":["file"]}"#,
        r#"{"name":"A","model":"openai/m","options":{"temperature":-1},"capabilities":[]}"#,
    ] {
        assert_eq!(
            response_with_body(port, "POST", &route, Some(&authorization), Some(invalid)).0,
            422
        );
    }
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn agent_get_is_scoped_to_its_workspace() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let root = path.join("workspaces");
    let mut first = WorkspaceOwner::create(&root, "First").unwrap();
    let first_id = first.manifest().id;
    let agent = first
        .create_agent(AgentSpec {
            name: "Assistant".into(),
            model: "openai/model".into(),
            options: Default::default(),
            capabilities: Vec::new(),
        })
        .unwrap();
    let agent_id = agent.id;
    first.close().unwrap();
    let second = WorkspaceOwner::create(&root, "Second").unwrap();
    let second_id = second.manifest().id;
    second.close().unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    let route = format!("/v1/workspaces/{first_id}/agents/{agent_id}");
    let (status, body, headers) = response(port, "GET", &route, Some(&authorization));
    assert_eq!(status, 200);
    assert_eq!(body["id"], agent_id.to_string());
    assert_eq!(body["workspace_id"], first_id.to_string());
    assert_eq!(body["name"], "Assistant");
    assert_eq!(body["model"], "openai/model");
    assert_eq!(body["options"], serde_json::json!({}));
    assert_eq!(body["capabilities"], serde_json::json!([]));
    assert!(
        headers
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("etag: \""))
    );
    assert_eq!(get(port, &route, None).0, 401);
    assert_eq!(
        get(
            port,
            &format!("/v1/workspaces/{second_id}/agents/{agent_id}"),
            Some(&authorization)
        )
        .0,
        404
    );
    assert_eq!(
        get(
            port,
            &format!("/v1/workspaces/{first_id}/agents/invalid"),
            Some(&authorization)
        )
        .0,
        404
    );
    fs::write(
        root.join(first_id.to_string())
            .join("agents")
            .join(format!("{agent_id}.toml")),
        "invalid",
    )
    .unwrap();
    let (status, body) = get(port, &route, Some(&authorization));
    assert_eq!(status, 503);
    assert_eq!(body["error"]["code"], "agent_unavailable");
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn agent_list_pages_valid_definitions() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let mut workspace = WorkspaceOwner::create(&path.join("workspaces"), "Research").unwrap();
    let workspace_id = workspace.manifest().id;
    for index in 0..101 {
        workspace
            .create_agent(AgentSpec {
                name: format!("Assistant {index}"),
                model: "openai/model".into(),
                options: Default::default(),
                capabilities: Vec::new(),
            })
            .unwrap();
    }
    workspace.close().unwrap();
    fs::write(
        path.join("workspaces")
            .join(workspace_id.to_string())
            .join("agents")
            .join(format!("{}.toml", WorkspaceId::generate())),
        "invalid",
    )
    .unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    let route = format!("/v1/workspaces/{workspace_id}/agents");
    assert_eq!(get(port, &route, None).0, 401);
    let (status, first) = get(port, &route, Some(&authorization));
    assert_eq!(status, 200);
    let items = first["items"].as_array().unwrap();
    assert_eq!(items.len(), 100);
    assert!(
        items
            .iter()
            .all(|item| item["workspace_id"] == workspace_id.to_string())
    );
    assert!(items.iter().all(|item| item["model"] == "openai/model"));
    let cursor = first["next_cursor"].as_str().unwrap();
    assert_eq!(cursor, items[99]["id"]);
    let (status, second) = get(
        port,
        &format!("{route}?cursor={cursor}"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert!(second["items"][0]["id"].as_str().unwrap() > cursor);
    assert_eq!(second["next_cursor"], serde_json::Value::Null);
    assert_eq!(
        get(
            port,
            &format!("{route}?cursor=invalid"),
            Some(&authorization)
        )
        .0,
        400
    );
    assert_eq!(
        get(port, &format!("{route}?extra=1"), Some(&authorization)).0,
        400
    );
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn session_create_checks_parent_references_and_default_project() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let root = path.join("workspaces");
    let mut workspace = WorkspaceOwner::create(&root, "Research").unwrap();
    let workspace_id = workspace.manifest().id;
    let agent_id = workspace
        .create_agent(AgentSpec {
            name: "Assistant".into(),
            model: "openai/model".into(),
            options: Default::default(),
            capabilities: Vec::new(),
        })
        .unwrap()
        .id;
    let project_id = workspace.create_project("Specific").unwrap().id;
    workspace.close().unwrap();
    let other = WorkspaceOwner::create(&root, "Other").unwrap();
    let other_id = other.manifest().id;
    other.close().unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    let route = format!("/v1/workspaces/{workspace_id}/sessions");
    for input in [
        format!(r#"{{"agent_id":"{agent_id}"}}"#),
        format!(r#"{{"agent_id":"{agent_id}","project_id":null}}"#),
    ] {
        let (status, created, headers) =
            response_with_body(port, "POST", &route, Some(&authorization), Some(&input));
        assert_eq!(status, 201);
        assert_eq!(created["project_id"], serde_json::Value::Null);
        assert_eq!(created["agent_id"], agent_id.to_string());
        assert_eq!(created["revision"], 0);
        assert_eq!(header(&headers, "etag"), "\"0\"");
        let session_route = format!("{route}/{}", created["id"].as_str().unwrap());
        assert_eq!(header(&headers, "location"), session_route);
        assert_eq!(get(port, &session_route, Some(&authorization)).1, created);
    }
    let input = format!(r#"{{"agent_id":"{agent_id}","project_id":"{project_id}"}}"#);
    let (status, selected, _) =
        response_with_body(port, "POST", &route, Some(&authorization), Some(&input));
    assert_eq!(status, 201);
    assert_eq!(selected["project_id"], project_id.to_string());
    assert_eq!(
        get(port, &route, Some(&authorization)).1["items"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let other_route = format!("/v1/workspaces/{other_id}/sessions");
    assert_eq!(
        response_with_body(
            port,
            "POST",
            &other_route,
            Some(&authorization),
            Some(&input)
        )
        .0,
        404
    );
    for invalid in [
        r#"{"agent_id":"invalid"}"#,
        &format!(r#"{{"agent_id":"{agent_id}","project_id":"default"}}"#),
    ] {
        assert_eq!(
            response_with_body(port, "POST", &route, Some(&authorization), Some(invalid)).0,
            422
        );
    }
    assert_eq!(
        response_with_body(
            port,
            "POST",
            &route,
            Some(&authorization),
            Some(&format!(r#"{{"agent_id":"{agent_id}","id":"client"}}"#))
        )
        .0,
        400
    );
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn session_get_exposes_project_selection_and_revision() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let root = path.join("workspaces");
    let mut workspace = WorkspaceOwner::create(&root, "Research").unwrap();
    let workspace_id = workspace.manifest().id;
    let agent_id = workspace
        .create_agent(AgentSpec {
            name: "Assistant".into(),
            model: "openai/model".into(),
            options: Default::default(),
            capabilities: Vec::new(),
        })
        .unwrap()
        .id;
    let project_id = workspace.create_project("Specific").unwrap().id;
    let default_session = workspace.create_session(None, agent_id).unwrap();
    let project_session = workspace
        .create_session(Some(project_id), agent_id)
        .unwrap();
    workspace.close().unwrap();
    let second = WorkspaceOwner::create(&root, "Other").unwrap();
    let second_id = second.manifest().id;
    second.close().unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    let route = format!(
        "/v1/workspaces/{workspace_id}/sessions/{}",
        default_session.id
    );
    assert_eq!(get(port, &route, None).0, 401);
    let (status, body) = get(port, &route, Some(&authorization));
    assert_eq!(status, 200);
    assert_eq!(body["id"], default_session.id.to_string());
    assert_eq!(body["workspace_id"], workspace_id.to_string());
    assert_eq!(body["agent_id"], agent_id.to_string());
    assert_eq!(body["project_id"], serde_json::Value::Null);
    assert_eq!(body["revision"], 0);
    assert!(body["created_at"].as_str().unwrap().ends_with('Z'));
    assert!(body["updated_at"].as_str().unwrap().ends_with('Z'));
    let project_route = format!(
        "/v1/workspaces/{workspace_id}/sessions/{}",
        project_session.id
    );
    assert_eq!(
        get(port, &project_route, Some(&authorization)).1["project_id"],
        project_id.to_string()
    );
    assert_eq!(
        get(
            port,
            &format!("/v1/workspaces/{second_id}/sessions/{}", default_session.id),
            Some(&authorization)
        )
        .0,
        404
    );
    assert_eq!(
        get(
            port,
            &format!(
                "/v1/workspaces/{workspace_id}/sessions/{}",
                SessionId::generate()
            ),
            Some(&authorization)
        )
        .0,
        404
    );
    assert_eq!(
        get(
            port,
            &format!("/v1/workspaces/{workspace_id}/sessions/invalid"),
            Some(&authorization)
        )
        .0,
        404
    );
    let list_route = format!("/v1/workspaces/{workspace_id}/sessions");
    let (status, all) = get(port, &list_route, Some(&authorization));
    assert_eq!(status, 200);
    assert_eq!(all["items"].as_array().unwrap().len(), 2);
    let (status, defaults) = get(
        port,
        &format!("{list_route}?project_id=default"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(defaults["items"].as_array().unwrap().len(), 1);
    assert_eq!(defaults["items"][0]["id"], default_session.id.to_string());
    let (status, selected) = get(
        port,
        &format!("{list_route}?project_id={project_id}"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(selected["items"].as_array().unwrap().len(), 1);
    assert_eq!(selected["items"][0]["id"], project_session.id.to_string());
    assert_eq!(get(port, &list_route, None).0, 401);
    assert_eq!(
        get(
            port,
            &format!("{list_route}?cursor=invalid"),
            Some(&authorization)
        )
        .0,
        400
    );
    assert_eq!(
        get(
            port,
            &format!("{list_route}?project_id=invalid"),
            Some(&authorization)
        )
        .0,
        400
    );
    assert_eq!(
        get(port, &format!("{list_route}?extra=1"), Some(&authorization)).0,
        400
    );
    assert_eq!(
        get(
            port,
            &format!("/v1/workspaces/{second_id}/sessions?project_id={project_id}"),
            Some(&authorization)
        )
        .0,
        404
    );
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn session_list_pages_over_one_hundred_rows() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let mut workspace = WorkspaceOwner::create(&path.join("workspaces"), "Research").unwrap();
    let workspace_id = workspace.manifest().id;
    let agent_id = workspace
        .create_agent(AgentSpec {
            name: "Assistant".into(),
            model: "openai/model".into(),
            options: Default::default(),
            capabilities: Vec::new(),
        })
        .unwrap()
        .id;
    let project_id = workspace.create_project("Specific").unwrap().id;
    for _ in 0..101 {
        workspace.create_session(None, agent_id).unwrap();
    }
    workspace
        .create_session(Some(project_id), agent_id)
        .unwrap();
    workspace.close().unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    let route = format!("/v1/workspaces/{workspace_id}/sessions");
    let (status, first) = get(port, &route, Some(&authorization));
    assert_eq!(status, 200);
    let items = first["items"].as_array().unwrap();
    assert_eq!(items.len(), 100);
    let cursor = first["next_cursor"].as_str().unwrap();
    assert_eq!(cursor, items[99]["id"]);
    let (status, second) = get(
        port,
        &format!("{route}?cursor={cursor}"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(second["items"].as_array().unwrap().len(), 2);
    assert!(second["items"][0]["id"].as_str().unwrap() > cursor);
    assert_eq!(second["next_cursor"], serde_json::Value::Null);
    let (status, selected) = get(
        port,
        &format!("{route}?project_id={project_id}"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(selected["items"].as_array().unwrap().len(), 1);
    let (status, defaults) = get(
        port,
        &format!("{route}?project_id=default"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(defaults["items"].as_array().unwrap().len(), 100);
    let cursor = defaults["next_cursor"].as_str().unwrap();
    let (status, remaining) = get(
        port,
        &format!("{route}?project_id=default&cursor={cursor}"),
        Some(&authorization),
    );
    assert_eq!(status, 200);
    assert_eq!(remaining["items"].as_array().unwrap().len(), 1);
    assert_eq!(remaining["next_cursor"], serde_json::Value::Null);
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

fn get(port: u16, path: &str, authorization: Option<&str>) -> (u16, serde_json::Value) {
    request(port, "GET", path, authorization)
}

#[test]
fn health_requires_the_current_instance_token() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let first = invoke(&path, &["api", "token", "create"]);
    assert!(first.status.success());
    let first = String::from_utf8(first.stdout).unwrap();
    let first = first.trim();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);

    for authorization in [None, Some("Bearer malformed"), Some("Basic wrong")] {
        let (status, body) = get(port, "/v1/health", authorization);
        assert_eq!(status, 401);
        assert_eq!(body["error"]["code"], "unauthorized");
    }
    let (status, body) = get(port, "/v1/health", Some(&format!("Bearer {first}")));
    assert_eq!(status, 200);
    assert_eq!(body["api_version"], 1);
    assert_eq!(body["status"]["ready"], true);
    assert_eq!(get(port, "/v1/missing", None).0, 401);
    let (status, body) = get(port, "/v1/missing", Some(&format!("Bearer {first}")));
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "not_found");
    for path in [
        "/v1/status",
        "/v1/config",
        "/v1/maintenance",
        "/v1/api/token",
    ] {
        assert_eq!(get(port, path, Some(&format!("Bearer {first}"))).0, 404);
    }
    assert_eq!(
        request(port, "POST", "/v1/stop", Some(&format!("Bearer {first}"))).0,
        404
    );
    assert_eq!(request(port, "POST", "/v1/health", None).0, 401);
    let (status, body) = request(port, "POST", "/v1/health", Some(&format!("Bearer {first}")));
    assert_eq!(status, 405);
    assert_eq!(body["error"]["code"], "method_not_allowed");

    let second = invoke(&path, &["api", "token", "rotate"]);
    assert!(second.status.success());
    let second = String::from_utf8(second.stdout).unwrap();
    assert_eq!(
        get(port, "/v1/health", Some(&format!("Bearer {first}"))).0,
        401
    );
    assert_eq!(
        get(
            port,
            "/v1/health",
            Some(&format!("Bearer {}", second.trim()))
        )
        .0,
        200
    );
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn occupied_port_prevents_readiness() {
    let path = home();
    init(&path);
    let _occupied = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = _occupied.local_addr().unwrap().port();
    let config_path = path.join("config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        config_path,
        config.replace("127.0.0.1:8765", &format!("127.0.0.1:{port}")),
    )
    .unwrap();
    let owner = invoke(&path, &["run"]);
    assert_eq!(owner.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&owner.stderr).contains("API bind"));
    assert!(
        !ethos_core::state::inspect(&path.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn two_instances_serve_distinct_ports_and_credentials() {
    let first_home = home();
    let second_home = home();
    init(&first_home);
    init(&second_home);
    let first_port = network::assign_api_port(&first_home);
    let second_port = network::assign_api_port(&second_home);
    assert_ne!(first_port, second_port);
    let first_token =
        String::from_utf8(invoke(&first_home, &["api", "token", "create"]).stdout).unwrap();
    let second_token =
        String::from_utf8(invoke(&second_home, &["api", "token", "create"]).stdout).unwrap();
    let first_auth = format!("Bearer {}", first_token.trim());
    let second_auth = format!("Bearer {}", second_token.trim());
    let start = |path: &Path| {
        Running(
            Command::new(env!("CARGO_BIN_EXE_ethos"))
                .arg("--home")
                .arg(path)
                .arg("run")
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };
    let mut first = start(&first_home);
    let mut second = start(&second_home);
    wait_ready(&first_home, &mut first);
    wait_ready(&second_home, &mut second);
    assert_eq!(get(first_port, "/v1/health", Some(&first_auth)).0, 200);
    assert_eq!(get(second_port, "/v1/health", Some(&second_auth)).0, 200);
    assert_eq!(get(first_port, "/v1/health", Some(&second_auth)).0, 401);
    assert_eq!(get(second_port, "/v1/health", Some(&first_auth)).0, 401);
    assert_eq!(
        response_with_body(
            first_port,
            "POST",
            "/v1/workspaces",
            Some(&first_auth),
            Some(r#"{"name":"First"}"#)
        )
        .0,
        201
    );
    assert_eq!(
        get(first_port, "/v1/workspaces", Some(&first_auth)).1["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        get(second_port, "/v1/workspaces", Some(&second_auth)).1["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert!(invoke(&first_home, &["stop"]).status.success());
    assert!(invoke(&second_home, &["stop"]).status.success());
    assert!(first.0.wait().unwrap().success());
    assert!(second.0.wait().unwrap().success());
    fs::remove_dir_all(first_home).unwrap();
    fs::remove_dir_all(second_home).unwrap();
}

#[test]
fn concurrent_clients_create_distinct_projects() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = String::from_utf8(invoke(&path, &["api", "token", "create"]).stdout).unwrap();
    let authorization = format!("Bearer {}", token.trim());
    let workspace = WorkspaceOwner::create(&path.join("workspaces"), "Research").unwrap();
    let workspace_id = workspace.manifest().id;
    workspace.close().unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);
    let route = format!("/v1/workspaces/{workspace_id}/projects");
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            response_with_body(
                port,
                "POST",
                &route,
                Some(&authorization),
                Some(r#"{"name":"First"}"#),
            )
        });
        let second = scope.spawn(|| {
            response_with_body(
                port,
                "POST",
                &route,
                Some(&authorization),
                Some(r#"{"name":"Second"}"#),
            )
        });
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_eq!(first.0, 201);
    assert_eq!(second.0, 201);
    assert_ne!(first.1["id"], second.1["id"]);
    let listed = get(port, &route, Some(&authorization)).1;
    assert_eq!(listed["items"].as_array().unwrap().len(), 2);
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[cfg(feature = "test-fixtures")]
fn session_fault_home(
    fault: &str,
    grace_seconds: u16,
) -> (
    std::path::PathBuf,
    u16,
    String,
    WorkspaceId,
    ethos_domain::workspace::agent::AgentId,
    std::path::PathBuf,
    Running,
) {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let config_path = path.join("config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        config_path,
        config.replace(
            "grace_seconds = 30",
            &format!("grace_seconds = {grace_seconds}"),
        ),
    )
    .unwrap();
    let token = String::from_utf8(invoke(&path, &["api", "token", "create"]).stdout).unwrap();
    let authorization = format!("Bearer {}", token.trim());
    let mut workspace = WorkspaceOwner::create(&path.join("workspaces"), "Research").unwrap();
    let workspace_id = workspace.manifest().id;
    let agent_id = workspace
        .create_agent(AgentSpec {
            name: "Assistant".into(),
            model: "openai/model".into(),
            options: Default::default(),
            capabilities: Vec::new(),
        })
        .unwrap()
        .id;
    workspace.close().unwrap();
    let signal = path.join("session-entered");
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .env("ETHOS_TEST_FAULT", fault)
            .env("ETHOS_TEST_SIGNAL", &signal)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);
    (
        path,
        port,
        authorization,
        workspace_id,
        agent_id,
        signal,
        owner,
    )
}

#[cfg(feature = "test-fixtures")]
fn wait_signal(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "fixture did not enter session work"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(feature = "test-fixtures")]
fn terminate(owner: &Running) {
    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(owner.0.id().to_string())
            .status()
            .unwrap()
            .success()
    );
}

#[cfg(feature = "test-fixtures")]
#[test]
fn admitted_session_finishes_during_orderly_shutdown() {
    let (path, port, authorization, workspace_id, agent_id, signal, mut owner) =
        session_fault_home("delay_session_create", 3);
    let route = format!("/v1/workspaces/{workspace_id}/sessions");
    let body = format!(r#"{{"agent_id":"{agent_id}"}}"#);
    let request = std::thread::spawn(move || {
        response_with_body(port, "POST", &route, Some(&authorization), Some(&body))
    });
    wait_signal(&signal);
    terminate(&owner);
    let (status, created, _) = request.join().unwrap();
    assert_eq!(status, 201);
    assert!(owner.0.wait().unwrap().success());
    assert!(
        ethos_core::state::inspect(&path.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    let workspace = WorkspaceOwner::open(&path.join("workspaces"), workspace_id).unwrap();
    let session_id: SessionId = created["id"].as_str().unwrap().parse().unwrap();
    assert!(workspace.session(session_id).is_ok());
    workspace.close().unwrap();
    fs::remove_dir_all(path).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn maintenance_rejects_new_session_while_admitted_one_finishes() {
    let (path, port, authorization, workspace_id, agent_id, signal, mut owner) =
        session_fault_home("delay_session_create", 3);
    let route = format!("/v1/workspaces/{workspace_id}/sessions");
    let body = format!(r#"{{"agent_id":"{agent_id}"}}"#);
    let first_route = route.clone();
    let first_body = body.clone();
    let first_auth = authorization.clone();
    let first = std::thread::spawn(move || {
        response_with_body(
            port,
            "POST",
            &first_route,
            Some(&first_auth),
            Some(&first_body),
        )
    });
    wait_signal(&signal);
    assert!(invoke(&path, &["maintenance", "enter"]).status.success());
    let (status, rejected, _) =
        response_with_body(port, "POST", &route, Some(&authorization), Some(&body));
    assert_eq!(status, 503);
    assert_eq!(rejected["error"]["code"], "maintenance");
    assert_eq!(get(port, "/v1/health", Some(&authorization)).0, 200);
    assert_eq!(first.join().unwrap().0, 201);
    assert_eq!(
        get(port, &route, Some(&authorization)).1["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(invoke(&path, &["maintenance", "leave"]).status.success());
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn blocked_database_work_expires_dirty_and_releases_locks_on_exit() {
    let (path, port, authorization, workspace_id, agent_id, signal, mut owner) =
        session_fault_home("block_session_create", 1);
    let route = format!("/v1/workspaces/{workspace_id}/sessions");
    let body = format!(r#"{{"agent_id":"{agent_id}"}}"#);
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(stream, "POST {route} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {authorization}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    wait_signal(&signal);
    assert!(WorkspaceOwner::open(&path.join("workspaces"), workspace_id).is_err());
    terminate(&owner);
    let deadline = Instant::now() + Duration::from_secs(3);
    let status = loop {
        if let Some(status) = owner.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "blocked work exceeded the shutdown deadline"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(4));
    assert!(
        !ethos_core::state::inspect(&path.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    let workspace = WorkspaceOwner::open(&path.join("workspaces"), workspace_id).unwrap();
    assert!(workspace.sessions(None).unwrap().is_empty());
    workspace.close().unwrap();
    drop(stream);
    fs::remove_dir_all(path).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn unexpected_api_exit_fails_the_owner_closed() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = String::from_utf8(invoke(&path, &["api", "token", "create"]).stdout).unwrap();
    let authorization = format!("Bearer {}", token.trim());
    let trigger = path.join("api-exit");
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .env("ETHOS_TEST_FAULT", "api_exit")
            .env("ETHOS_TEST_TRIGGER", &trigger)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);
    assert_eq!(get(port, "/v1/health", Some(&authorization)).0, 200);
    fs::write(trigger, b"exit").unwrap();
    assert_eq!(owner.0.wait().unwrap().code(), Some(4));
    assert!(
        !ethos_core::state::inspect(&path.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    fs::remove_dir_all(path).unwrap();
}

fn start_turn_daemon(path: &Path) -> Running {
    start_turn_daemon_with(path, &mut Command::new(env!("CARGO_BIN_EXE_ethos")))
}

fn start_turn_daemon_with(path: &Path, command: &mut Command) -> Running {
    let mut owner = Running(
        command
            .arg("--home")
            .arg(path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_ready(path, &mut owner);
    owner
}

struct TurnFixture {
    workspace_id: WorkspaceId,
    path: std::path::PathBuf,
    port: u16,
    authorization: String,
    session: SessionId,
    other: SessionId,
    route: String,
    provider: TcpListener,
}

fn turn_fixture() -> TurnFixture {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    // Leave generation pending so the session stays busy until cancellation.
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(path.join("config.toml"))
        .unwrap();
    writeln!(
        config,
        "\n[ollama]\nbase_url = \"http://{}/v1\"",
        provider.local_addr().unwrap()
    )
    .unwrap();
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let mut workspace = WorkspaceOwner::create(&path.join("workspaces"), "Research").unwrap();
    let workspace_id = workspace.manifest().id;
    let agent = workspace
        .create_agent(AgentSpec {
            name: "Assistant".into(),
            model: "ollama/fixture".into(),
            options: Default::default(),
            capabilities: vec![],
        })
        .unwrap();
    let session = workspace.create_session(None, agent.id).unwrap().id;
    let other = workspace.create_session(None, agent.id).unwrap().id;
    workspace.close().unwrap();
    TurnFixture {
        workspace_id,
        path,
        port,
        authorization,
        session,
        other,
        route: format!("/v1/workspaces/{workspace_id}/sessions/{session}/turns"),
        provider,
    }
}

#[test]
fn malformed_stored_credential_rejects_admission_without_blaming_the_message() {
    let f = turn_fixture();
    assert!(
        invoke(
            &f.path,
            &["provider", "credential", "set", "ollama", "fixture"]
        )
        .status
        .success()
    );
    fs::write(
        f.path.join("secrets/providers/ollama"),
        b"private-fixture\n",
    )
    .unwrap();
    let mut owner = start_turn_daemon(&f.path);
    let auth = Some(f.authorization.as_str());
    let (status, body, _) = response_with_headers(
        f.port,
        "POST",
        &f.route,
        auth,
        Some(r#"{"content":"hello"}"#),
        &[("Idempotency-Key", "first")],
    );
    assert_eq!(status, 503);
    assert_eq!(body["error"]["code"], "provider_credential_invalid");
    assert!(!body.to_string().contains("private-fixture"));
    let history = format!("{}/events", f.route.strip_suffix("/turns").unwrap());
    assert_eq!(
        get(f.port, &history, auth).1["items"],
        serde_json::json!([])
    );
    assert!(invoke(&f.path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(f.path).unwrap();
}

#[test]
fn turn_routes_require_auth_and_preserve_session_scoped_replay_and_cancellation() {
    let TurnFixture {
        path,
        port,
        authorization,
        session,
        other,
        route,
        provider: _provider,
        ..
    } = turn_fixture();
    let mut owner = start_turn_daemon(&path);
    let auth = Some(authorization.as_str());
    let submit = |headers: &[(&str, &str)], body: &str| {
        response_with_headers(port, "POST", &route, auth, Some(body), headers)
    };
    let key = ("Idempotency-Key", "first");
    let input = r#"{"content":"hello"}"#;
    assert_eq!(request(port, "POST", &route, None).0, 401);
    for headers in [vec![], vec![("Idempotency-Key", " ")], vec![key, key]] {
        assert_eq!(submit(&headers, input).0, 400);
    }
    assert_eq!(submit(&[key], r#"{"content":[]}"#).0, 400);
    assert_eq!(submit(&[key], r#"{"content":"hi","model":"other"}"#).0, 400);
    let oversized = serde_json::json!({"content": "a".repeat(64 * 1024)}).to_string();
    assert_eq!(submit(&[key], &oversized).0, 413);
    let (code, created, headers) = submit(&[key], input);
    assert_eq!(code, 202, "{created}");
    let location = header(&headers, "location");
    assert_eq!(
        location,
        format!("{route}/{}", created["id"].as_str().unwrap())
    );
    let (code, replay, headers) = submit(&[key], input);
    assert_eq!(code, 202);
    assert_eq!(replay, created);
    assert_eq!(header(&headers, "location"), location);
    let (code, conflict, _) = submit(&[key], r#"{"content":"different"}"#);
    assert_eq!(code, 409);
    assert_eq!(conflict["error"]["code"], "idempotency_conflict");
    let (code, busy, _) = submit(&[("Idempotency-Key", "second")], input);
    assert_eq!(code, 409);
    assert_eq!(busy["error"]["code"], "session_busy");

    let wrong = location.replace(&session.to_string(), &other.to_string());
    assert_eq!(get(port, &wrong, auth).0, 404);
    assert_eq!(
        request(port, "POST", &format!("{wrong}/cancel"), auth).0,
        404
    );
    let cancel = format!("{location}/cancel");
    assert_eq!(get(port, location, None).0, 401);
    assert_eq!(request(port, "POST", &cancel, None).0, 401);
    for _ in 0..2 {
        assert_eq!(request(port, "POST", &cancel, auth).0, 204);
    }
    let (code, status) = get(port, location, auth);
    assert_eq!(code, 200);
    assert_eq!(status["state"], "cancelled");
    assert!(status["created_at"].is_string());
    assert!(status["updated_at"].is_string());
    assert_eq!(submit(&[key], input).1, created);
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}

// HTTP/1.0 gives us a close-delimited body without a chunk decoder.
fn open_events(f: &TurnFixture, path: &str, after: Option<u64>) -> BufReader<TcpStream> {
    let mut socket = TcpStream::connect(("127.0.0.1", f.port)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    write!(
        socket,
        "GET {path} HTTP/1.0\r\nHost: localhost\r\nAuthorization: {}\r\n",
        f.authorization
    )
    .unwrap();
    if let Some(id) = after {
        write!(socket, "Last-Event-ID: {id}\r\n").unwrap();
    }
    write!(socket, "\r\n").unwrap();
    let mut reader = BufReader::new(socket);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
    }
    assert!(headers.starts_with("HTTP/1.0 200"), "{headers}");
    assert_eq!(header(&headers, "content-type"), "text/event-stream");
    assert_eq!(header(&headers, "x-accel-buffering"), "no");
    reader
}

fn read_frame(reader: &mut BufReader<TcpStream>) -> Option<(u64, String, serde_json::Value)> {
    let mut frame = String::new();
    while !frame.ends_with("\n\n") {
        if reader.read_line(&mut frame).unwrap() == 0 {
            assert!(frame.is_empty());
            return None;
        }
    }
    Some((
        header(&frame, "id").parse().unwrap(),
        header(&frame, "event").to_owned(),
        serde_json::from_str(header(&frame, "data")).unwrap(),
    ))
}

#[test]
fn turn_events_follow_resume_and_replay_after_restart() {
    let f = turn_fixture();
    let mut owner = start_turn_daemon(&f.path);
    let auth = Some(f.authorization.as_str());
    let submit = |key| {
        let (code, _, headers) = response_with_headers(
            f.port,
            "POST",
            &f.route,
            auth,
            Some(r#"{"content":"hello\nworld"}"#),
            &[("Idempotency-Key", key)],
        );
        assert_eq!(code, 202);
        header(&headers, "location").to_owned()
    };
    let first = submit("first");
    let events = format!("{first}/events");
    assert_eq!(get(f.port, &events, None).0, 401);
    let cursor = "Last-Event-ID";
    for invalid in [
        vec![(cursor, "")],
        vec![(cursor, "+1")],
        vec![(cursor, "abc")],
        vec![(cursor, "18446744073709551616")],
        vec![(cursor, "1"), (cursor, "2")],
    ] {
        assert_eq!(
            response_with_headers(f.port, "GET", &events, auth, None, &invalid).0,
            400
        );
    }
    let mut live = open_events(&f, &events, None);
    let (id, kind, payload) = read_frame(&mut live).unwrap();
    assert_eq!(kind, "user_input_original");
    assert_eq!(payload["text"], "hello\nworld");
    drop(live);
    let mut resumed = open_events(&f, &events, Some(id));
    assert_eq!(
        request(f.port, "POST", &format!("{first}/cancel"), auth).0,
        204
    );
    let frames: Vec<_> = std::iter::from_fn(|| read_frame(&mut resumed)).collect();
    let mut last = id;
    for (sequence, _, _) in &frames {
        assert_eq!(*sequence, last + 1);
        last = *sequence;
    }
    let terminal = frames.last().unwrap();
    assert_eq!(terminal.1, "turn_state");
    assert_eq!(terminal.2["state"], "cancelled");
    let mut replay = open_events(&f, &events, Some(id));
    assert!(std::iter::from_fn(|| read_frame(&mut replay)).eq(frames));
    assert!(read_frame(&mut open_events(&f, &events, Some(last))).is_none());

    let second = submit("second");
    let events = format!("{second}/events");
    assert_eq!(
        response_with_headers(
            f.port,
            "GET",
            &events,
            auth,
            None,
            &[(cursor, &last.to_string())]
        )
        .0,
        422
    );
    let mut active = open_events(&f, &events, None);
    let (start, _, _) = read_frame(&mut active).unwrap();
    owner.0.kill().unwrap();
    owner.0.wait().unwrap();
    drop((active, resumed, replay));
    assert!(!live_ready(
        &f.path,
        Instant::now() + Duration::from_secs(1)
    ));
    let mut restarted = start_turn_daemon(&f.path);
    let mut recovered = open_events(&f, &events, Some(start));
    let (_, kind, terminal) = std::iter::from_fn(|| read_frame(&mut recovered))
        .last()
        .unwrap();
    assert_eq!(kind, "turn_state");
    assert_eq!(terminal["state"], "interrupted");
    assert_eq!(terminal["cause"], "restart");
    assert!(invoke(&f.path, &["stop"]).status.success());
    assert!(restarted.0.wait().unwrap().success());
    fs::remove_dir_all(f.path).unwrap();
}

#[test]
fn session_history_pages_raw_events_and_context_tracks_the_admitted_revision() {
    let f = turn_fixture();
    let mut workspace = WorkspaceOwner::open(&f.path.join("workspaces"), f.workspace_id).unwrap();
    let mut session = workspace.session(f.session).unwrap();
    for _ in 0..100 {
        session = workspace
            .append_session_event(f.session, session.revision, "note", r#"{"text":"earlier"}"#)
            .unwrap();
    }
    let agent = workspace.agent(session.agent_id).unwrap();
    workspace.close().unwrap();
    let mut daemon = start_turn_daemon(&f.path);
    let auth = Some(f.authorization.as_str());
    let events = format!("{}/events", f.route.strip_suffix("/turns").unwrap());
    assert_eq!(get(f.port, &events, None).0, 401);
    for cursor in ["0", "-1", "abc", "9223372036854775808", "1&cursor=2"] {
        assert_eq!(
            get(f.port, &format!("{events}?cursor={cursor}"), auth).0,
            400
        );
    }
    let (code, page) = get(f.port, &events, auth);
    assert_eq!(code, 200);
    assert_eq!(page["items"].as_array().unwrap().len(), 100);
    assert_eq!(page["items"][0]["payload"]["text"], "earlier");
    assert!(page["items"][0]["turn_id"].is_null());
    assert!(page["next_cursor"].is_null());
    let (code, turn, headers) = response_with_headers(
        f.port,
        "POST",
        &f.route,
        auth,
        Some(r#"{"content":"private input"}"#),
        &[("Idempotency-Key", "context")],
    );
    assert_eq!(code, 202);
    let location = header(&headers, "location");
    let context = format!("{location}/context");
    assert_eq!(get(f.port, &context, None).0, 401);
    let other = |url: &str| url.replace(&f.session.to_string(), &f.other.to_string());
    assert_eq!(get(f.port, &other(&context), auth).0, 404);
    assert_eq!(
        get(f.port, &other(&events), auth).1["items"],
        serde_json::json!([])
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let snapshot = loop {
        let (code, view) = get(f.port, &context, auth);
        assert_eq!(code, 200, "{view}");
        if !view["requests"].as_array().unwrap().is_empty() {
            break view;
        }
        assert!(Instant::now() < deadline, "no generation snapshot");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(snapshot["current_revision"], agent.revision.to_string());
    assert_eq!(snapshot["snapshot_revision"], snapshot["current_revision"]);
    assert!(!snapshot.to_string().contains("private input"));
    let generation = &snapshot["requests"][0];
    assert_eq!(generation["purpose"], "generation");
    assert!(generation["input_tokens"].is_null());
    assert!(
        generation["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["kind"] == "effective" && s["decision"] == "included")
    );
    assert_eq!(
        request(f.port, "POST", &format!("{location}/cancel"), auth).0,
        204
    );
    let page = get(f.port, &events, auth).1;
    assert_eq!(page["next_cursor"], 100);
    let tail = get(f.port, &format!("{events}?cursor=100"), auth).1;
    assert!(tail["next_cursor"].is_null());
    let items = tail["items"].as_array().unwrap();
    assert_eq!(items[0]["payload"]["text"], "private input");
    for (index, event) in items.iter().enumerate() {
        assert_eq!(event["sequence"], 101 + index);
        assert_eq!(event["turn_id"], turn["id"]);
    }
    assert_eq!(items.last().unwrap()["payload"]["state"], "cancelled");
    let (code, _, _) = response_with_precondition(
        f.port,
        "PUT",
        &format!("/v1/workspaces/{}/agents/{}", f.workspace_id, agent.id),
        auth,
        Some(r#"{"name":"Changed","model":"ollama/fixture","options":{},"capabilities":[]}"#),
        Some(&format!("\"{}\"", agent.revision)),
    );
    assert_eq!(code, 200);
    let changed = get(f.port, &context, auth).1;
    assert_eq!(changed["snapshot_revision"], snapshot["snapshot_revision"]);
    assert!(changed["current_revision"].is_string());
    assert_ne!(changed["current_revision"], changed["snapshot_revision"]);
    assert!(invoke(&f.path, &["stop"]).status.success());
    assert!(daemon.0.wait().unwrap().success());
    fs::remove_dir_all(f.path).unwrap();
}

// Seed historical prices and missing observations without contacting a provider.
fn usage_workspace(root: &Path, name: &str) -> (WorkspaceId, String, SessionId) {
    let mut workspace = WorkspaceOwner::create(root, name).unwrap();
    let id = workspace.manifest().id;
    let agent = workspace
        .create_agent(AgentSpec {
            name: "Assistant".into(),
            model: "ollama/fixture".into(),
            options: Default::default(),
            capabilities: vec![],
        })
        .unwrap();
    let project = workspace.create_project("Notes").unwrap().id;
    let session = workspace
        .create_session(Some(project), agent.id)
        .unwrap()
        .id;
    workspace.close().unwrap();
    let mut db =
        rusqlite::Connection::open(root.join(id.to_string()).join("workspace.sqlite")).unwrap();
    let tx = db.transaction().unwrap();
    // Identical request IDs in separate workspaces exercise the compound cursor.
    for n in 0..50 {
        tx.execute("INSERT INTO model_requests
            (id,project_id,session_id,purpose,provider_id,model_name,api_surface,state,started_at,
             input_tokens,output_tokens,cached_input_tokens,reasoning_output_tokens,
             input_tokens_estimate,output_tokens_estimate,estimated_cost_usd,cost_basis,metadata_source,metadata_revision)
            VALUES (?1,?2,?3,'generation','openai','team/model','chat','completed','2026-01-01T00:00:00.000Z',
                    10,4,2,1,12,6,0.125,'provider_usage','models.dev','rev-1')",
            rusqlite::params![format!("00000000-0000-4000-8000-{n:012}"),project.to_string(),session.to_string()]).unwrap();
    }
    tx.execute("INSERT INTO model_requests
        (id,project_id,session_id,purpose,provider_id,model_name,api_surface,state,started_at,
         input_tokens_estimate,output_tokens_estimate,estimated_cost_usd,cost_basis)
        VALUES ('00000000-0000-4000-8000-000000000050',?1,?2,'summary','openai','team/model','chat','completed',
                '2026-01-02T00:00:00.000Z',20,5,0.25,'estimated_usage')",
        rusqlite::params![project.to_string(),session.to_string()]).unwrap();
    tx.execute_batch("INSERT INTO model_requests
        (id,project_id,purpose,provider_id,model_name,api_surface,state,started_at,input_tokens_estimate,estimated_cost_usd,cost_basis)
        VALUES ('00000000-0000-4000-8000-000000000051','default','generation','ollama','team/model','chat','unknown','2026-01-03T00:00:00.000Z',7,NULL,'unknown'),
               ('00000000-0000-4000-8000-000000000052','default','generation','openai','other','chat','completed','2026-01-04T00:00:00.000Z',8,0.5,'partial')").unwrap();
    tx.commit().unwrap();
    (id, project.to_string(), session)
}

#[test]
fn usage_filters_and_pages_reconcile_across_workspace_ledgers() {
    let path = home();
    init(&path);
    let port = network::assign_api_port(&path);
    let token = invoke(&path, &["api", "token", "create"]);
    assert!(token.status.success());
    let authorization = format!("Bearer {}", String::from_utf8(token.stdout).unwrap().trim());
    let auth = Some(authorization.as_str());
    let root = path.join("workspaces");
    let (one, project, session) = usage_workspace(&root, "One");
    let (two, _, _) = usage_workspace(&root, "Two");
    let mut daemon = start_turn_daemon(&path);
    let read = |url: &str| {
        let (code, value) = get(port, url, auth);
        assert_eq!(code, 200, "{url} {value}");
        value
    };
    for route in ["/v1/usage", "/v1/usage/requests"] {
        assert_eq!(get(port, route, None).0, 401);
        for invalid in [
            "workspace_id=bad",
            "session_id=bad",
            "project_id=bad",
            "model=bad",
            "until=2026-02-30T00:00:00Z",
            "from=2026-01-02T00:00:00Z&until=2026-01-01T00:00:00Z",
            "from=2026-01-01T00:00:00.0001Z",
            "cursor=bad",
            "unexpected=yes",
        ] {
            assert_eq!(
                get(port, &format!("{route}?{invalid}"), auth).0,
                400,
                "{invalid}"
            );
        }
    }
    let totals = read("/v1/usage");
    assert_eq!(totals["requests"], 106);
    assert_eq!(totals["summary_requests"], 2);
    assert_eq!(totals["missing_usage_requests"], 6);
    assert_eq!(totals["missing_cost_requests"], 2);
    assert_eq!(totals["estimated_usage_cost_requests"], 2);
    assert_eq!(totals["partial_cost_requests"], 2);
    assert_eq!(totals["input_tokens"], 1000);
    assert_eq!(totals["estimated_cost_usd"], 14.0);
    let first = read("/v1/usage/requests");
    let mut rows = first["items"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 100);
    let cursor = first["next_cursor"].as_str().unwrap();
    let second = read(&format!("/v1/usage/requests?cursor={cursor}"));
    assert!(second["next_cursor"].is_null());
    rows.extend_from_slice(second["items"].as_array().unwrap());
    assert_eq!(rows.len(), 106);
    let key = |r: &serde_json::Value| (r["workspace_id"].to_string(), r["request_id"].to_string());
    assert!(rows.windows(2).all(|pair| key(&pair[0]) < key(&pair[1])));
    assert_eq!(rows[0]["metadata_revision"], "rev-1");
    assert_eq!(rows[0]["metadata_source"], "models.dev");
    assert_eq!(rows[50]["purpose"], "summary");
    assert_eq!(rows[50]["missing_usage"], true);
    assert_eq!(rows[51]["missing_cost"], true);
    assert_eq!(rows[52]["partial_cost"], true);
    for field in [
        "input_tokens",
        "output_tokens",
        "cached_input_tokens",
        "reasoning_output_tokens",
        "input_tokens_estimate",
        "output_tokens_estimate",
    ] {
        assert_eq!(
            totals[field],
            rows.iter().filter_map(|r| r[field].as_u64()).sum::<u64>()
        );
    }
    assert_eq!(
        totals["estimated_cost_usd"],
        rows.iter()
            .filter_map(|r| r["estimated_cost_usd"].as_f64())
            .sum::<f64>()
    );
    for (filter, count) in [
        (format!("workspace_id={one}"), 53),
        (format!("project_id={project}"), 51),
        (format!("session_id={session}"), 51),
        (format!("workspace_id={two}&session_id={session}"), 0),
        ("project_id=default".into(), 4),
        ("model=ollama/team/model".into(), 2),
        (
            format!(
                "workspace_id={one}&project_id={project}&session_id={session}&model=openai/team/model&from=2026-01-01T19:00:00-05:00&until=2026-01-03T00:00:00Z"
            ),
            1,
        ),
        ("until=2026-01-02T00:00:00Z".into(), 100),
    ] {
        assert_eq!(
            read(&format!("/v1/usage?{filter}"))["requests"],
            count,
            "{filter}"
        );
        let page = read(&format!("/v1/usage/requests?{filter}"));
        assert_eq!(page["items"].as_array().unwrap().len(), count);
        assert!(page["next_cursor"].is_null());
    }
    let local = read("/v1/usage?model=ollama/team/model");
    assert!(local["estimated_cost_usd"].is_null());
    assert!(local["input_tokens"].is_null());
    assert_eq!(local["input_tokens_estimate"], 14);
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(daemon.0.wait().unwrap().success());
    fs::remove_dir_all(path).unwrap();
}
