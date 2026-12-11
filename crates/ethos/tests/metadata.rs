#![cfg(feature = "test-fixtures")]

use std::{
    fs,
    io::Read,
    path::Path,
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[path = "support/network.rs"]
mod network;

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn invoke(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ethos"))
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .unwrap()
}

fn start(home: &Path, behaviour: &str) -> Running {
    Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(home)
            .arg("run")
            .env("ETHOS_TEST_METADATA", behaviour)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

fn wait_ready(home: &Path, owner: &mut Running) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = owner.0.try_wait().unwrap() {
            let mut log = String::new();
            owner
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut log)
                .unwrap();
            panic!("daemon exited during startup: {status}: {log}");
        }
        let status = invoke(home, &["status", "--json"]);
        if status.status.success() {
            let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
            if status["ready"] == true {
                return status;
            }
        }
        assert!(Instant::now() < deadline, "metadata prevented readiness");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_exit(owner: &mut Running) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = owner.0.try_wait().unwrap() {
            assert!(status.success());
            return;
        }
        assert!(Instant::now() < deadline, "metadata prevented shutdown");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn startup_uses_cached_or_empty_metadata_and_cancels_http_on_shutdown() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let home = std::env::temp_dir().join(format!("em-{}-{nonce:x}", std::process::id()));
    assert!(invoke(&home, &["init"]).status.success());
    network::assign_api_port(&home);
    let path = home.join("cache/model-metadata/litellm.json");

    let mut owner = start(&home, "offline");
    let status = wait_ready(&home, &mut owner);
    assert_eq!(status["state"], "degraded");
    assert!(
        status["degraded"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cause| cause["service"] == "model_metadata")
    );
    assert!(!path.exists());
    assert!(invoke(&home, &["stop"]).status.success());
    wait_exit(&mut owner);

    let mut owner = start(&home, "valid");
    assert_eq!(wait_ready(&home, &mut owner)["state"], "ready");
    let original: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(original["etag"], "\"fixture\"");
    assert!(invoke(&home, &["stop"]).status.success());
    wait_exit(&mut owner);

    let mut owner = start(&home, "offline");
    assert_eq!(wait_ready(&home, &mut owner)["state"], "degraded");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap(),
        original
    );
    assert!(invoke(&home, &["stop"]).status.success());
    wait_exit(&mut owner);

    let mut owner = start(&home, "valid");
    assert_eq!(wait_ready(&home, &mut owner)["state"], "ready");
    let checked: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(checked["revision"], original["revision"]);
    assert_eq!(checked["fetched_at"], original["fetched_at"]);
    assert!(invoke(&home, &["stop"]).status.success());
    wait_exit(&mut owner);

    let mut owner = start(&home, "slow");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !home.join("run/control.sock").exists() {
        assert!(owner.0.try_wait().unwrap().is_none());
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        Command::new("kill")
            .args(["-TERM", &owner.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    wait_exit(&mut owner);
    let stopped: serde_json::Value =
        serde_json::from_slice(&invoke(&home, &["status", "--json"]).stdout).unwrap();
    assert_eq!(stopped["clean_shutdown"], true);
    fs::remove_dir_all(home).unwrap();
}
