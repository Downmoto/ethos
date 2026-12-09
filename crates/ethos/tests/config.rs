use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[path = "support/network.rs"]
mod network;

fn invoke(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ethos"))
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn stopped_config_show_tracks_file_and_default_sources() {
    let home = std::env::temp_dir().join(format!("ethos-config-{}", std::process::id()));
    assert!(invoke(&home, &["init"]).status.success());
    let show = invoke(&home, &["config", "show"]);
    assert!(show.status.success());
    let output = String::from_utf8(show.stdout).unwrap();
    assert!(output.contains("logging.level = info (file)"));
    assert!(output.contains("shutdown.grace_seconds = 30 (file)"));
    assert!(output.contains("api.listen = 127.0.0.1:8765 (file)"));

    fs::write(home.join("config.toml"), "schema_version = 1\n").unwrap();
    let show = invoke(&home, &["config", "show"]);
    assert!(show.status.success());
    let output = String::from_utf8(show.stdout).unwrap();
    assert!(output.contains("logging.level = info (default)"));
    assert!(output.contains("shutdown.grace_seconds = 30 (default)"));
    assert!(output.contains("api.listen = 127.0.0.1:8765 (default)"));

    fs::write(
        home.join("config.toml"),
        "schema_version = 1\nextra = true\n",
    )
    .unwrap();
    let check = invoke(&home, &["config", "check"]);
    assert_eq!(check.status.code(), Some(2));
    let error = String::from_utf8(check.stderr).unwrap();
    assert!(error.contains("config.toml"));
    assert!(error.contains("invalid instance TOML at byte"));
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn configured_log_level_filters_daemon_events() {
    // Stop the spawned daemon if an assertion fails before the stop command.
    struct Running(std::process::Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let home = std::env::temp_dir().join(format!("ethos-log-{}", std::process::id()));
    assert!(invoke(&home, &["init"]).status.success());
    fs::write(
        home.join("config.toml"),
        "schema_version = 1\n[logging]\nlevel = \"off\"\n",
    )
    .unwrap();
    network::assign_api_port(&home);
    let log_path = home.with_extension("stderr");
    let log = fs::File::create(&log_path).unwrap();
    let mut owner = Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(&home)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = owner.0.try_wait().unwrap() {
            panic!("owner exited early: {status}");
        }
        if home.join("run/control.sock").exists() {
            let status = invoke(&home, &["status", "--json"]);
            if status.status.success() {
                let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
                if status["state"] == "ready" {
                    break;
                }
            }
        }
        assert!(Instant::now() < deadline, "owner did not become ready");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(fs::read(&log_path).unwrap().is_empty());
    assert!(invoke(&home, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    assert!(fs::read(&log_path).unwrap().is_empty());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn connected_read_failure_never_falls_back_to_stopped_state() {
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    let home = std::env::temp_dir().join(format!("ec-fail-{}", std::process::id()));
    assert!(invoke(&home, &["init"]).status.success());
    let listener = UnixListener::bind(home.join("run/control.sock")).unwrap();
    for args in [vec!["config", "show"], vec!["status", "--json"]] {
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (mut stream, _) = listener.accept().unwrap();
                stream.read_to_end(&mut Vec::new()).unwrap();
                // Lose the reply with a free instance lock, so disk fallback would succeed.
            });
            let output = invoke(&home, &args);
            server.join().unwrap();
            assert_eq!(output.status.code(), Some(3));
            assert!(output.stdout.is_empty());
        });
    }
    drop(listener);
    fs::remove_dir_all(home).unwrap();
}
