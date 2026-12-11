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
            .env(
                "ETHOS_TEST_METADATA_REQUESTS",
                home.join("metadata-requests"),
            )
            .env(
                "ETHOS_TEST_METADATA_SIGNAL",
                home.join("metadata-save-entered"),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

fn init_home() -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let home = std::env::temp_dir().join(format!("er-{}-{nonce:x}-{sequence}", std::process::id()));
    assert!(invoke(&home, &["init"]).status.success());
    network::assign_api_port(&home);
    home
}

fn status(home: &Path) -> serde_json::Value {
    serde_json::from_slice(&invoke(home, &["status", "--json"]).stdout).unwrap()
}

fn reload_client(home: &Path) -> Running {
    Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(home)
            .arg("reload")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

fn wait_for(home: &Path, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "metadata fixture timed out in {}",
            home.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn reload_validates_first_reports_partial_success_and_recovers_with_forced_gets() {
    let home = init_home();
    let mut owner = start(&home, "reload-sequence");
    let original = wait_ready(&home, &mut owner)["model_metadata"]["revision"].clone();
    let config = home.join("config.toml");
    let initial = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        initial.replace("grace_seconds = 30", "grace_seconds = 0"),
    )
    .unwrap();
    assert_eq!(invoke(&home, &["reload"]).status.code(), Some(2));
    fs::write(
        &config,
        initial.replace("level = \"info\"", "level = \"debug\""),
    )
    .unwrap();
    assert_eq!(invoke(&home, &["reload"]).status.code(), Some(2));
    assert_eq!(
        fs::read_to_string(home.join("metadata-requests")).unwrap(),
        "none\n"
    );
    assert_eq!(status(&home)["config_generation"], 0);

    fs::write(
        &config,
        initial.replace("grace_seconds = 30", "grace_seconds = 12"),
    )
    .unwrap();
    let partial = invoke(&home, &["reload"]);
    assert_eq!(partial.status.code(), Some(3));
    let message = String::from_utf8_lossy(&partial.stderr);
    assert!(message.contains("configuration applied (generation 1)"));
    assert!(message.contains(original.as_str().unwrap()));
    assert!(message.contains("metadata offline fixture"));
    assert!(
        String::from_utf8_lossy(&invoke(&home, &["config", "show"]).stdout)
            .contains("shutdown.grace_seconds = 12")
    );
    let partial = status(&home);
    assert_eq!(partial["state"], "degraded");
    assert_eq!(partial["config_generation"], 1);
    assert_eq!(partial["model_metadata"]["revision"], original);

    let success = invoke(&home, &["reload"]);
    assert!(success.status.success());
    assert!(String::from_utf8_lossy(&success.stdout).contains("metadata revision:"));
    let refreshed = status(&home);
    assert_eq!(refreshed["state"], "ready");
    assert_eq!(refreshed["config_generation"], 2);
    assert_ne!(refreshed["model_metadata"]["revision"], original);

    assert!(invoke(&home, &["maintenance", "enter"]).status.success());
    let mut first = reload_client(&home);
    let mut second = reload_client(&home);
    wait_exit(&mut first);
    wait_exit(&mut second);
    let concurrent = status(&home);
    assert_eq!(concurrent["config_generation"], 4);
    assert_eq!(concurrent["state"], "maintenance");
    assert_eq!(
        concurrent["model_metadata"]["revision"],
        refreshed["model_metadata"]["revision"]
    );
    assert_eq!(
        fs::read_to_string(home.join("metadata-requests")).unwrap(),
        "none\n".repeat(5)
    );
    assert!(invoke(&home, &["maintenance", "leave"]).status.success());
    assert!(invoke(&home, &["stop"]).status.success());
    wait_exit(&mut owner);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn reload_work_survives_client_disconnect() {
    let home = init_home();
    let mut owner = start(&home, "reload-delayed");
    let original = wait_ready(&home, &mut owner)["model_metadata"]["revision"].clone();
    let reload = reload_client(&home);
    wait_for(&home, || {
        fs::read_to_string(home.join("metadata-requests"))
            .unwrap()
            .lines()
            .count()
            == 2
    });
    drop(reload);
    let refreshed = status(&home);
    assert_eq!(refreshed["config_generation"], 1);
    assert_ne!(refreshed["model_metadata"]["revision"], original);
    assert!(invoke(&home, &["stop"]).status.success());
    wait_exit(&mut owner);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn shutdown_cancels_reload_http_and_expires_dirty_for_blocked_cache_work() {
    for behaviour in ["reload-slow", "save-block"] {
        let home = init_home();
        let config = home.join("config.toml");
        fs::write(
            &config,
            fs::read_to_string(&config)
                .unwrap()
                .replace("grace_seconds = 30", "grace_seconds = 1"),
        )
        .unwrap();
        let mut owner = start(&home, behaviour);
        wait_ready(&home, &mut owner);
        let reload = reload_client(&home);
        wait_for(&home, || {
            if behaviour == "save-block" {
                home.join("metadata-save-entered").exists()
            } else {
                fs::read_to_string(home.join("metadata-requests"))
                    .unwrap()
                    .lines()
                    .count()
                    == 2
            }
        });
        assert!(
            Command::new("kill")
                .args(["-TERM", &owner.0.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        let deadline = Instant::now() + Duration::from_secs(4);
        let exit = loop {
            if let Some(exit) = owner.0.try_wait().unwrap() {
                break exit;
            }
            assert!(
                Instant::now() < deadline,
                "metadata work ignored shutdown deadline"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(exit.success(), behaviour == "reload-slow");
        if behaviour == "save-block" {
            assert_eq!(exit.code(), Some(4));
        }
        assert_eq!(status(&home)["clean_shutdown"], behaviour == "reload-slow");
        drop(reload);
        fs::remove_dir_all(home).unwrap();
    }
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
        if home.join("run/control.sock").exists() {
            let status = invoke(home, &["status", "--json"]);
            if status.status.success() {
                let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
                if status["ready"] == true {
                    return status;
                }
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
    let startup_status = wait_ready(&home, &mut owner);
    assert_eq!(startup_status["state"], "degraded");
    assert!(
        startup_status["degraded"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cause| cause["service"] == "model_metadata")
    );
    assert!(!path.exists());
    let partial = invoke(&home, &["reload"]);
    assert_eq!(partial.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&partial.stderr).contains("retained metadata revision: none"));
    assert_eq!(status(&home)["ready"], true);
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
