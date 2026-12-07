use ethos_domain::workspace::owner::WorkspaceOwner;
use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[path = "support/network.rs"]
mod network;

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(home: &Path, action: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ethos"));
    command.arg("--home").arg(home).arg(action);
    command
}

fn init(home: &Path) -> u16 {
    assert!(command(home, "init").status().unwrap().success());
    network::assign_api_port(home)
}

fn start(home: &Path) -> Running {
    let log = fs::File::create(home.with_extension("stderr")).unwrap();
    Running(
        command(home, "run")
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    )
}

#[cfg(feature = "test-fixtures")]
fn start_with_fault(home: &Path, fault: &str) -> Running {
    let log = fs::File::create(home.with_extension("stderr")).unwrap();
    Running(
        command(home, "run")
            .env("ETHOS_TEST_FAULT", fault)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    )
}

fn wait_owned(home: &Path, process: &mut Running) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = process.0.try_wait().unwrap() {
            let error = fs::read_to_string(home.with_extension("stderr")).unwrap();
            panic!("owner exited early: {status}: {error}");
        }
        if fs::read_to_string(home.with_extension("stderr"))
            .unwrap()
            .contains("instance ownership acquired")
        {
            return;
        }
        assert!(Instant::now() < deadline, "owner did not acquire lock");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn request(home: &Path, bytes: &[u8]) -> serde_json::Value {
    let mut stream = UnixStream::connect(home.join("run/control.sock")).unwrap();
    stream.write_all(bytes).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    serde_json::from_str(&response).unwrap()
}

#[test]
fn damaged_workspace_is_isolated_and_healthy_workspace_stays_owned() {
    let home = std::env::temp_dir().join(format!("ethos-workspace-health-{}", std::process::id()));
    init(&home);
    let root = home.join("workspaces");
    let good = WorkspaceOwner::create(&root, "Good").unwrap();
    let good_id = good.manifest().id;
    good.close().unwrap();
    let bad = WorkspaceOwner::create(&root, "Bad").unwrap();
    let bad_id = bad.manifest().id;
    bad.close().unwrap();
    fs::write(
        root.join(bad_id.to_string()).join("workspace.toml"),
        "invalid",
    )
    .unwrap();

    let mut owner = start(&home);
    wait_owned(&home, &mut owner);
    let status = request(&home, br#"{"v":1,"op":"status"}"#);
    assert_eq!(status["result"]["Ok"]["state"], "degraded");
    assert_eq!(status["result"]["Ok"]["ready"], true);
    assert_eq!(
        status["result"]["Ok"]["degraded"][0]["service"],
        "workspace_registry"
    );
    assert_eq!(
        status["result"]["Ok"]["degraded"][0]["code"],
        "invalid_config"
    );
    assert_eq!(
        status["result"]["Ok"]["degraded"][0]["resource_id"],
        bad_id.to_string()
    );
    assert!(WorkspaceOwner::open(&root, good_id).is_err());
    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(owner.0.wait().unwrap().success());
    WorkspaceOwner::open(&root, good_id)
        .unwrap()
        .close()
        .unwrap();
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn processes_own_homes_exclusively_and_release_after_exit() {
    let root = std::env::temp_dir().join(format!("ethos-ownership-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let first = root.join("first");
    let second = root.join("second");
    let first_port = init(&first);
    let second_port = init(&second);
    assert_ne!(first_port, second_port);
    let mut first_owner = start(&first);
    let mut second_owner = start(&second);
    wait_owned(&first, &mut first_owner);
    wait_owned(&second, &mut second_owner);
    let cli_status = command(&first, "status").arg("--json").output().unwrap();
    assert!(cli_status.status.success());
    let cli_status: serde_json::Value = serde_json::from_slice(&cli_status.stdout).unwrap();
    assert_eq!(cli_status["state"], "ready");
    assert_eq!(cli_status["admitting"], true);
    let config_path = first.join("config.toml");
    let api_config = format!("[api]\nlisten = \"127.0.0.1:{first_port}\"\n");
    fs::write(
        &config_path,
        format!("schema_version = 1\n[shutdown]\ngrace_seconds = 12\n{api_config}"),
    )
    .unwrap();
    let show = command(&first, "config").arg("show").output().unwrap();
    assert!(show.status.success());
    assert!(String::from_utf8_lossy(&show.stdout).contains("shutdown.grace_seconds = 30 (file)"));
    let reload = command(&first, "reload").output().unwrap();
    assert!(reload.status.success());
    assert!(String::from_utf8_lossy(&reload.stdout).contains("config generation: 1"));
    let show = command(&first, "config").arg("show").output().unwrap();
    let shown = String::from_utf8(show.stdout).unwrap();
    assert!(shown.contains("logging.level = info (default)"));
    assert!(shown.contains("shutdown.grace_seconds = 12 (file)"));
    assert!(shown.contains(&format!("api.listen = 127.0.0.1:{first_port} (file)")));
    fs::write(
        &config_path,
        "schema_version = 1\n[shutdown]\ngrace_seconds = 0\n",
    )
    .unwrap();
    let invalid = command(&first, "reload").output().unwrap();
    assert_eq!(invalid.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("invalid_config"));
    let other_port = if first_port == u16::MAX {
        first_port - 1
    } else {
        first_port + 1
    };
    fs::write(
        &config_path,
        format!("schema_version = 1\n[shutdown]\ngrace_seconds = 10\n[api]\nlisten = \"127.0.0.1:{other_port}\"\n"),
    )
    .unwrap();
    let restart = command(&first, "reload").output().unwrap();
    assert_eq!(restart.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&restart.stderr).contains("restart_required"));
    assert!(String::from_utf8_lossy(&restart.stderr).contains("api.listen"));
    let show = command(&first, "config").arg("show").output().unwrap();
    assert!(String::from_utf8_lossy(&show.stdout).contains("shutdown.grace_seconds = 12 (file)"));
    assert!(
        String::from_utf8_lossy(&show.stdout)
            .contains(&format!("api.listen = 127.0.0.1:{first_port} (file)"))
    );
    assert_eq!(
        request(&first, br#"{"v":1,"op":"status"}"#)["result"]["Ok"]["config_generation"],
        1
    );
    fs::write(
        &config_path,
        format!("schema_version = 1\n[shutdown]\ngrace_seconds = 12\n{api_config}"),
    )
    .unwrap();
    assert!(
        command(&first, "maintenance")
            .arg("enter")
            .output()
            .unwrap()
            .status
            .success()
    );
    let maintenance = request(&first, br#"{"v":1,"op":"status"}"#);
    assert_eq!(maintenance["result"]["Ok"]["state"], "maintenance");
    assert_eq!(maintenance["result"]["Ok"]["admitting"], false);
    assert!(
        command(&first, "maintenance")
            .arg("leave")
            .output()
            .unwrap()
            .status
            .success()
    );
    let status = request(&first, br#"{"v":1,"op":"status"}"#);
    assert!(status["result"].get("Ok").is_some());
    assert_eq!(status["result"]["Ok"]["state"], "ready");
    assert_eq!(status["result"]["Ok"]["run_generation"], 1);
    assert_eq!(status["result"]["Ok"]["admitting"], true);
    assert_ne!(
        status["result"]["Ok"]["instance_id"],
        request(&second, br#"{"v":1,"op":"status"}"#)["result"]["Ok"]["instance_id"]
    );
    assert_eq!(
        fs::metadata(first.join("run/control.sock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let oversized = vec![b'x'; 65_537];
    for invalid in [
        br#"{"v":2,"op":"status"}"#.as_slice(),
        br#"{"v":1,"op":"unknown"}"#.as_slice(),
        br#"{"v":1,"op":"status","extra":true}"#.as_slice(),
        br#"{"v":1,"op":"status""#.as_slice(),
        oversized.as_slice(),
    ] {
        assert_eq!(
            request(&first, invalid)["result"]["Err"]["code"],
            "invalid_request"
        );
    }
    assert!(
        !ethos_core::state::inspect(&first.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    assert!(
        !ethos_core::state::inspect(&second.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    let collision = command(&first, "run").output().unwrap();
    assert_eq!(collision.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&collision.stderr).contains("instance_busy"));

    let result = Command::new("kill")
        .arg("-TERM")
        .arg(first_owner.0.id().to_string())
        .status()
        .unwrap();
    assert!(result.success());
    assert!(first_owner.0.wait().unwrap().success());
    assert!(first.join("instance.lock").exists());
    assert!(!first.join("run/control.sock").exists());
    let stopped = command(&first, "status").arg("--json").output().unwrap();
    assert!(stopped.status.success());
    let stopped: serde_json::Value = serde_json::from_slice(&stopped.stdout).unwrap();
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(stopped["clean_shutdown"], true);
    assert!(
        ethos_core::state::inspect(&first.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    let unexpected = first.join("run/control.sock");
    fs::write(&unexpected, b"keep this file").unwrap();
    let rejected = command(&first, "run").output().unwrap();
    assert_eq!(rejected.status.code(), Some(4));
    assert_eq!(fs::read(&unexpected).unwrap(), b"keep this file");
    let failed = command(&first, "status").arg("--json").output().unwrap();
    assert!(failed.status.success());
    let failed: serde_json::Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["clean_shutdown"], false);
    assert!(
        !ethos_core::state::inspect(&first.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    fs::remove_file(&unexpected).unwrap();
    let stale = UnixListener::bind(&unexpected).unwrap();
    drop(stale);
    let mut restarted_first = start(&first);
    wait_owned(&first, &mut restarted_first);
    assert_eq!(
        request(&first, br#"{"v":1,"op":"status"}"#)["result"]["Ok"]["state"],
        "ready"
    );
    let stop = command(&first, "stop").output().unwrap();
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert_eq!(stop.stdout, b"stopped\n");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(first.join("instance.lock"))
        .unwrap();
    assert!(lock.try_lock().is_ok());
    drop(lock);
    assert!(!first.join("run/control.sock").exists());
    assert!(restarted_first.0.wait().unwrap().success());
    assert!(
        ethos_core::state::inspect(&first.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    assert!(second_owner.0.try_wait().unwrap().is_none());

    second_owner.0.kill().unwrap();
    assert!(!second_owner.0.wait().unwrap().success());
    let dirty = ethos_core::state::inspect(&second.join("state.sqlite")).unwrap();
    assert!(!dirty.clean_shutdown);
    assert_eq!(dirty.run_generation, 1);
    let mut replacement = start(&second);
    wait_owned(&second, &mut replacement);
    let restarted = ethos_core::state::inspect(&second.join("state.sqlite")).unwrap();
    assert!(!restarted.clean_shutdown);
    assert_eq!(restarted.run_generation, 2);
    assert!(
        fs::read_to_string(second.with_extension("stderr"))
            .unwrap()
            .contains("interrupted prior run detected")
    );
    assert!(second.join("instance.lock").exists());
    drop(replacement);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn expired_stop_keeps_dirty_marker_for_next_run() {
    let home = std::env::temp_dir().join(format!("ed-{}", std::process::id()));
    let port = init(&home);
    fs::write(
        home.join("config.toml"),
        format!("schema_version = 1\n[shutdown]\ngrace_seconds = 1\n[api]\nlisten = \"127.0.0.1:{port}\"\n"),
    )
    .unwrap();
    let mut owner = start_with_fault(&home, "during_stop");
    wait_owned(&home, &mut owner);
    let stop = command(&home, "stop").output().unwrap();
    let error = String::from_utf8_lossy(&stop.stderr);
    match stop.status.code() {
        Some(4) => assert!(error.contains("deadline_expired"), "{error}"),
        Some(3) => assert!(error.contains("unavailable"), "{error}"),
        code => panic!("unexpected stop exit {code:?}: {error}"),
    }
    assert_eq!(owner.0.wait().unwrap().code(), Some(4));
    assert!(
        !ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );

    let mut replacement = start(&home);
    wait_owned(&home, &mut replacement);
    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(replacement.0.wait().unwrap().success());
    assert!(
        ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn termination_after_control_bind_recovers_on_next_run() {
    let home = std::env::temp_dir().join(format!("eb-{}", std::process::id()));
    init(&home);
    let mut owner = start_with_fault(&home, "after_control_bind");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = owner.0.try_wait().unwrap() {
            let error = fs::read_to_string(home.with_extension("stderr")).unwrap();
            panic!("owner exited early: {status}: {error}");
        }
        if home.join("run/control.sock").exists() {
            let status = command(&home, "status").arg("--json").output().unwrap();
            if status.status.success() {
                let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
                if status["state"] == "starting" {
                    break;
                }
            }
        }
        assert!(Instant::now() < deadline, "control did not report startup");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(home.join("run/control.sock").exists());
    assert!(
        !ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    owner.0.kill().unwrap();
    assert!(!owner.0.wait().unwrap().success());

    let mut replacement = start(&home);
    wait_owned(&home, &mut replacement);
    let state = ethos_core::state::inspect(&home.join("state.sqlite")).unwrap();
    assert_eq!(state.run_generation, 2);
    assert!(!state.clean_shutdown);
    assert!(
        fs::read_to_string(home.with_extension("stderr"))
            .unwrap()
            .contains("interrupted prior run detected")
    );
    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(replacement.0.wait().unwrap().success());
    assert!(
        ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn optional_start_failure_reports_degraded_health() {
    let home = std::env::temp_dir().join(format!("eo-{}", std::process::id()));
    init(&home);
    let mut owner = start_with_fault(&home, "optional_start_failure");
    wait_owned(&home, &mut owner);
    let status = request(&home, br#"{"v":1,"op":"status"}"#);
    assert_eq!(status["result"]["Ok"]["state"], "degraded");
    assert_eq!(status["result"]["Ok"]["ready"], true);
    assert_eq!(status["result"]["Ok"]["admitting"], true);
    assert_eq!(
        status["result"]["Ok"]["degraded"][0]["service"],
        "fault_fixture"
    );
    assert_eq!(status["result"]["Ok"]["degraded"][0]["code"], "unavailable");

    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(owner.0.wait().unwrap().success());
    assert!(
        ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn termination_during_recovery_keeps_admission_closed() {
    let home = std::env::temp_dir().join(format!("er-{}", std::process::id()));
    init(&home);
    let mut first = start(&home);
    wait_owned(&home, &mut first);
    first.0.kill().unwrap();
    assert!(!first.0.wait().unwrap().success());

    let mut recovering = start_with_fault(&home, "during_recovery");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = recovering.0.try_wait().unwrap() {
            let error = fs::read_to_string(home.with_extension("stderr")).unwrap();
            panic!("recovery exited early: {status}: {error}");
        }
        if fs::read_to_string(home.with_extension("stderr"))
            .unwrap()
            .contains("fixture recovery entered")
        {
            break;
        }
        assert!(Instant::now() < deadline, "recovery hook did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let status = request(&home, br#"{"v":1,"op":"status"}"#);
    assert_eq!(status["result"]["Ok"]["state"], "starting");
    assert_eq!(status["result"]["Ok"]["admitting"], false);
    recovering.0.kill().unwrap();
    assert!(!recovering.0.wait().unwrap().success());
    let state = ethos_core::state::inspect(&home.join("state.sqlite")).unwrap();
    assert_eq!(state.run_generation, 2);
    assert!(!state.clean_shutdown);

    let mut replacement = start(&home);
    wait_owned(&home, &mut replacement);
    assert_eq!(
        ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .run_generation,
        3
    );
    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(replacement.0.wait().unwrap().success());
    assert!(
        ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn termination_after_dirty_commit_recovers_on_next_run() {
    let home = std::env::temp_dir().join(format!("ec-{}", std::process::id()));
    init(&home);
    let failed = command(&home, "run")
        .env("ETHOS_TEST_FAULT", "after_dirty_commit")
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(!home.join("run/control.sock").exists());
    let state = ethos_core::state::inspect(&home.join("state.sqlite")).unwrap();
    assert_eq!(state.run_generation, 1);
    assert!(!state.clean_shutdown);

    let mut replacement = start(&home);
    wait_owned(&home, &mut replacement);
    assert!(
        fs::read_to_string(home.with_extension("stderr"))
            .unwrap()
            .contains("interrupted prior run detected")
    );
    assert_eq!(
        ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .run_generation,
        2
    );
    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(replacement.0.wait().unwrap().success());
    assert!(
        ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn termination_after_lock_preserves_clean_marker() {
    let home = std::env::temp_dir().join(format!("el-{}", std::process::id()));
    init(&home);
    let failed = command(&home, "run")
        .env("ETHOS_TEST_FAULT", "after_lock")
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(!home.join("run/control.sock").exists());
    let state = ethos_core::state::inspect(&home.join("state.sqlite")).unwrap();
    assert_eq!(state.run_generation, 0);
    assert!(state.clean_shutdown);

    let mut replacement = start(&home);
    wait_owned(&home, &mut replacement);
    assert!(
        !fs::read_to_string(home.with_extension("stderr"))
            .unwrap()
            .contains("interrupted prior run detected")
    );
    assert_eq!(
        ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .run_generation,
        1
    );
    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(replacement.0.wait().unwrap().success());
    fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn termination_before_clean_commit_leaves_dirty_marker() {
    let home = std::env::temp_dir().join(format!("ef-{}", std::process::id()));
    init(&home);
    let mut owner = start_with_fault(&home, "before_clean_commit");
    wait_owned(&home, &mut owner);
    let stop = command(&home, "stop").output().unwrap();
    assert_eq!(stop.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&stop.stderr).contains("unavailable"));
    assert!(!owner.0.wait().unwrap().success());
    assert!(!home.join("run/control.sock").exists());
    let state = ethos_core::state::inspect(&home.join("state.sqlite")).unwrap();
    assert_eq!(state.run_generation, 1);
    assert!(!state.clean_shutdown);

    let mut replacement = start(&home);
    wait_owned(&home, &mut replacement);
    assert!(
        fs::read_to_string(home.with_extension("stderr"))
            .unwrap()
            .contains("interrupted prior run detected")
    );
    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(replacement.0.wait().unwrap().success());
    assert!(
        ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn recovery_finishes_before_dependent_start_and_readiness() {
    let home = std::env::temp_dir().join(format!("eo2-{}", std::process::id()));
    init(&home);
    let mut first = start(&home);
    wait_owned(&home, &mut first);
    first.0.kill().unwrap();
    assert!(!first.0.wait().unwrap().success());

    let mut recovering = start_with_fault(&home, "recovery_order");
    wait_owned(&home, &mut recovering);
    let log = fs::read_to_string(home.with_extension("stderr")).unwrap();
    let recovered = log.find("fixture recovery completed").unwrap();
    let dependent = log.find("fixture dependent started").unwrap();
    let ready = log.find("instance ownership acquired").unwrap();
    assert!(recovered < dependent && dependent < ready);
    let status = request(&home, br#"{"v":1,"op":"status"}"#);
    assert_eq!(status["result"]["Ok"]["state"], "ready");
    assert_eq!(status["result"]["Ok"]["run_generation"], 2);
    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(recovering.0.wait().unwrap().success());
    fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn critical_recovery_failure_stays_unready_and_dirty() {
    let home = std::env::temp_dir().join(format!("efr-{}", std::process::id()));
    init(&home);
    let mut first = start(&home);
    wait_owned(&home, &mut first);
    first.0.kill().unwrap();
    assert!(!first.0.wait().unwrap().success());

    let failed = command(&home, "run")
        .env("ETHOS_TEST_FAULT", "critical_recovery_failure")
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(4));
    let error = String::from_utf8(failed.stderr).unwrap();
    assert!(error.contains("fixture recovery unresolved"));
    assert!(!error.contains("instance ownership acquired"), "{error}");
    assert!(!home.join("run/control.sock").exists());
    let state = ethos_core::state::inspect(&home.join("state.sqlite")).unwrap();
    assert_eq!(state.run_generation, 2);
    assert!(!state.clean_shutdown);

    let mut replacement = start(&home);
    wait_owned(&home, &mut replacement);
    assert_eq!(
        request(&home, br#"{"v":1,"op":"status"}"#)["result"]["Ok"]["state"],
        "ready"
    );
    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(replacement.0.wait().unwrap().success());
    fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn unresolved_recovery_failure_removes_control_socket() {
    let home = std::env::temp_dir().join(format!("eur-{}", std::process::id()));
    init(&home);
    let mut first = start(&home);
    wait_owned(&home, &mut first);
    first.0.kill().unwrap();
    assert!(!first.0.wait().unwrap().success());

    let failed = command(&home, "run")
        .env("ETHOS_TEST_FAULT", "unresolved_recovery_stop")
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(4));
    assert!(!home.join("run/control.sock").exists());
    assert!(
        !ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn sigint_stops_cleanly_and_releases_ownership() {
    let home = std::env::temp_dir().join(format!("ei-{}", std::process::id()));
    init(&home);
    let mut owner = start(&home);
    wait_owned(&home, &mut owner);

    let signal = Command::new("kill")
        .arg("-INT")
        .arg(owner.0.id().to_string())
        .status()
        .unwrap();
    assert!(signal.success());
    assert!(owner.0.wait().unwrap().success());
    assert!(!home.join("run/control.sock").exists());
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.join("instance.lock"))
        .unwrap();
    assert!(lock.try_lock().is_ok());
    assert!(
        ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn signal_during_recovery_exits_at_shutdown_deadline() {
    let home = std::env::temp_dir().join(format!("es-{}", std::process::id()));
    let port = init(&home);
    fs::write(
        home.join("config.toml"),
        format!("schema_version = 1\n[shutdown]\ngrace_seconds = 1\n[api]\nlisten = \"127.0.0.1:{port}\"\n"),
    )
    .unwrap();
    let mut first = start(&home);
    wait_owned(&home, &mut first);
    first.0.kill().unwrap();
    assert!(!first.0.wait().unwrap().success());

    let mut recovering = start_with_fault(&home, "during_recovery");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if fs::read_to_string(home.with_extension("stderr"))
            .unwrap()
            .contains("fixture recovery entered")
        {
            break;
        }
        assert!(recovering.0.try_wait().unwrap().is_none());
        assert!(Instant::now() < deadline, "recovery hook did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let signal = Command::new("kill")
        .arg("-TERM")
        .arg(recovering.0.id().to_string())
        .status()
        .unwrap();
    assert!(signal.success());
    let deadline = Instant::now() + Duration::from_secs(4);
    let exit = loop {
        if let Some(exit) = recovering.0.try_wait().unwrap() {
            break exit;
        }
        assert!(Instant::now() < deadline, "shutdown exceeded its deadline");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(exit.code(), Some(4));
    assert!(
        fs::read_to_string(home.with_extension("stderr"))
            .unwrap()
            .contains("deadline_expired")
    );
    assert!(
        !ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    let mut replacement = start(&home);
    wait_owned(&home, &mut replacement);
    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(replacement.0.wait().unwrap().success());
    fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "test-fixtures")]
#[test]
fn blocking_stop_hook_exits_at_shutdown_deadline() {
    let home = std::env::temp_dir().join(format!("ebs-{}", std::process::id()));
    let port = init(&home);
    fs::write(
        home.join("config.toml"),
        format!("schema_version = 1\n[shutdown]\ngrace_seconds = 1\n[api]\nlisten = \"127.0.0.1:{port}\"\n"),
    )
    .unwrap();
    let mut owner = start_with_fault(&home, "stop_ignores_deadline");
    wait_owned(&home, &mut owner);
    let signal = Command::new("kill")
        .arg("-TERM")
        .arg(owner.0.id().to_string())
        .status()
        .unwrap();
    assert!(signal.success());
    let deadline = Instant::now() + Duration::from_secs(4);
    let exit = loop {
        if let Some(exit) = owner.0.try_wait().unwrap() {
            break exit;
        }
        assert!(Instant::now() < deadline, "stop exceeded its deadline");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(exit.code(), Some(4));
    assert!(
        fs::read_to_string(home.with_extension("stderr"))
            .unwrap()
            .contains("deadline_expired")
    );
    assert!(
        !ethos_core::state::inspect(&home.join("state.sqlite"))
            .unwrap()
            .clean_shutdown
    );
    let mut replacement = start(&home);
    wait_owned(&home, &mut replacement);
    assert!(command(&home, "stop").output().unwrap().status.success());
    assert!(replacement.0.wait().unwrap().success());
    fs::remove_dir_all(home).unwrap();
}
