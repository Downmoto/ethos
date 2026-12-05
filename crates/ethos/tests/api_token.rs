use ethos_core::{state, token::verifies};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "support/network.rs"]
mod network;

fn home(name: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "e-{name}-{}-{:06x}",
        std::process::id(),
        nonce % 0xffffff
    ))
}

fn invoke(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ethos"))
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .unwrap()
}

fn token(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.stderr.windows(3).any(|bytes| bytes == b"e1_"));
    let value = String::from_utf8(output.stdout).unwrap();
    let value = value.trim_end_matches('\n');
    assert_eq!(value.len(), 67);
    assert!(value.starts_with("e1_"));
    value.to_owned()
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_ready(home: &Path, owner: &mut Running) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = owner.0.try_wait().unwrap() {
            panic!("owner exited early: {status}");
        }
        if home.join("run/control.sock").exists() {
            let status = invoke(home, &["status", "--json"]);
            if status.status.success() {
                let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
                if status["state"] == "ready" {
                    return;
                }
            }
        }
        assert!(Instant::now() < deadline, "owner did not become ready");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn stopped_homes_issue_independent_credentials() {
    let first_home = home("token-a");
    let second_home = home("token-b");
    for path in [&first_home, &second_home] {
        assert!(invoke(path, &["init"]).status.success());
    }
    let first = token(invoke(&first_home, &["api", "token", "create"]));
    let duplicate = invoke(&first_home, &["api", "token", "create"]);
    assert_eq!(duplicate.status.code(), Some(2));
    assert!(duplicate.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&duplicate.stderr).contains(&first));
    let second = token(invoke(&second_home, &["api", "token", "create"]));
    let first_hash = state::api_credential_hash(&first_home.join("state.sqlite"))
        .unwrap()
        .unwrap();
    let second_hash = state::api_credential_hash(&second_home.join("state.sqlite"))
        .unwrap()
        .unwrap();
    assert!(verifies(&first, &first_hash));
    assert!(!verifies(&first, &second_hash));
    assert!(verifies(&second, &second_hash));

    let rotated = token(invoke(&first_home, &["api", "token", "rotate"]));
    let rotated_hash = state::api_credential_hash(&first_home.join("state.sqlite"))
        .unwrap()
        .unwrap();
    assert!(!verifies(&first, &rotated_hash));
    assert!(verifies(&rotated, &rotated_hash));
    assert!(verifies(&second, &second_hash));
    fs::remove_dir_all(first_home).unwrap();
    fs::remove_dir_all(second_home).unwrap();
}

#[test]
fn running_home_publishes_rotations_without_leaking_tokens() {
    let path = home("token-live");
    assert!(invoke(&path, &["init"]).status.success());
    network::assign_api_port(&path);
    let log_path = path.with_extension("stderr");
    let log = fs::File::create(&log_path).unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);
    let first = token(invoke(&path, &["api", "token", "create"]));
    let second = token(invoke(&path, &["api", "token", "rotate"]));
    let hash = state::api_credential_hash(&path.join("state.sqlite"))
        .unwrap()
        .unwrap();
    assert!(!verifies(&first, &hash));
    assert!(verifies(&second, &hash));
    for args in [&["status", "--json"][..], &["config", "show"][..]] {
        let output = invoke(&path, args);
        assert!(output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains(&first));
        assert!(!String::from_utf8_lossy(&output.stdout).contains(&second));
    }
    let duplicate = invoke(&path, &["api", "token", "create"]);
    assert_eq!(duplicate.status.code(), Some(2));
    assert!(duplicate.stdout.is_empty());
    assert!(invoke(&path, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    let logs = fs::read_to_string(&log_path).unwrap();
    assert!(!logs.contains(&first));
    assert!(!logs.contains(&second));
    fs::remove_dir_all(path).unwrap();
    fs::remove_file(log_path).unwrap();
}

#[test]
fn failed_output_can_be_recovered_by_rotation() {
    let path = home("token-output");
    assert!(invoke(&path, &["init"]).status.success());
    let (reader, writer) = UnixStream::pair().unwrap();
    drop(reader);
    let output = Command::new(env!("CARGO_BIN_EXE_ethos"))
        .arg("--home")
        .arg(&path)
        .args(["api", "token", "create"])
        .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer)))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&output.stderr).contains("rotate to recover"));
    assert!(
        state::api_credential_hash(&path.join("state.sqlite"))
            .unwrap()
            .is_some()
    );
    let replacement = token(invoke(&path, &["api", "token", "rotate"]));
    let hash = state::api_credential_hash(&path.join("state.sqlite"))
        .unwrap()
        .unwrap();
    assert!(verifies(&replacement, &hash));
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn lost_rotation_response_does_not_retry_locally() {
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    let path = home("lost-response");
    assert!(invoke(&path, &["init"]).status.success());
    let first = token(invoke(&path, &["api", "token", "create"]));
    let committed = ethos_core::token::ApiToken::generate().unwrap();
    let expected_hash = *committed.hash();
    let listener = UnixListener::bind(path.join("run/control.sock")).unwrap();
    let server_path = path.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        stream.read_to_end(&mut request).unwrap();
        state::rotate_api_credential(&server_path.join("state.sqlite"), &expected_hash).unwrap();
        // Lose the reply after committing, with no instance lock preventing fallback.
    });
    let output = invoke(&path, &["api", "token", "rotate"]);
    server.join().unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("uncertain"));
    let actual = state::api_credential_hash(&path.join("state.sqlite"))
        .unwrap()
        .unwrap();
    assert_eq!(actual, expected_hash);
    assert!(!verifies(&first, &actual));
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn stalled_credential_write_obeys_shutdown_deadline() {
    use std::io::Write;
    let path = home("token-stall");
    assert!(invoke(&path, &["init"]).status.success());
    network::assign_api_port(&path);
    let config_path = path.join("config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        config_path,
        config.replace("grace_seconds = 30", "grace_seconds = 1"),
    )
    .unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&path)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_ready(&path, &mut owner);
    let db = rusqlite::Connection::open(path.join("state.sqlite")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut stream = UnixStream::connect(path.join("run/control.sock")).unwrap();
    stream
        .write_all(br#"{"v":1,"op":"api_token_create"}"#)
        .unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    // The instance must process SIGTERM while the credential transaction is blocked.
    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(owner.0.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let status = loop {
        if let Some(status) = owner.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "credential work blocked shutdown"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(4));
    db.execute_batch("ROLLBACK").unwrap();
    assert!(
        !state::inspect(&path.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    assert!(
        state::api_credential_hash(&path.join("state.sqlite"))
            .unwrap()
            .is_none()
    );
    drop(db);
    fs::remove_dir_all(path).unwrap();
}
