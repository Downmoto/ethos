use ethos_domain::workspace::{WorkspaceId, owner::WorkspaceOwner, registry::WorkspaceRegistry};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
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

fn invoke(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ethos"))
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .unwrap()
}

fn start(home: &Path) -> Running {
    let log = fs::File::create(home.with_extension("stderr")).unwrap();
    Running(
        Command::new(env!("CARGO_BIN_EXE_ethos"))
            .arg("--home")
            .arg(home)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    )
}

fn wait_ready(home: &Path, process: &mut Running) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = process.0.try_wait().unwrap() {
            panic!(
                "owner exited early: {status}: {}",
                fs::read_to_string(home.with_extension("stderr")).unwrap()
            );
        }
        // A status probe before socket binding can acquire the home lock first.
        if home.join("run/control.sock").exists() {
            let output = invoke(home, &["status", "--json"]);
            if output.status.success() {
                let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                if status["ready"] == true {
                    return;
                }
            }
        }
        assert!(Instant::now() < deadline, "owner did not become ready");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn copy_directory(source: &Path, destination: &Path) {
    let metadata = fs::metadata(source).unwrap();
    assert!(metadata.is_dir());
    fs::create_dir(destination).unwrap();
    fs::set_permissions(destination, metadata.permissions()).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[tokio::test]
async fn clean_workspace_copy_keeps_id_and_data_in_another_instance() {
    let base = std::env::temp_dir().join(format!("ew-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let source = base.join("source");
    let destination = base.join("destination");
    for home in [&source, &destination] {
        assert!(invoke(home, &["init"]).status.success());
        network::assign_api_port(home);
    }
    let source_root = source.join("workspaces");
    let first = WorkspaceOwner::create(&source_root, "Portable").unwrap();
    let id = first.manifest().id;
    first.close().unwrap();
    WorkspaceOwner::create(&source_root, "Other")
        .unwrap()
        .close()
        .unwrap();
    let note = source_root
        .join(id.to_string())
        .join("projects/default/files/note.txt");
    fs::write(&note, b"portable data").unwrap();
    fs::set_permissions(&note, fs::Permissions::from_mode(0o600)).unwrap();

    let mut source_owner = start(&source);
    wait_ready(&source, &mut source_owner);
    assert!(invoke(&source, &["stop"]).status.success());
    assert!(source_owner.0.wait().unwrap().success());

    let destination_root = destination.join("workspaces");
    copy_directory(
        &source_root.join(id.to_string()),
        &destination_root.join(id.to_string()),
    );
    let mut source_owner = start(&source);
    let mut destination_owner = start(&destination);
    wait_ready(&source, &mut source_owner);
    wait_ready(&destination, &mut destination_owner);
    assert!(WorkspaceOwner::open(&source_root, id).is_err());
    assert!(WorkspaceOwner::open(&destination_root, id).is_err());
    assert!(invoke(&source, &["stop"]).status.success());
    assert!(invoke(&destination, &["stop"]).status.success());
    assert!(source_owner.0.wait().unwrap().success());
    assert!(destination_owner.0.wait().unwrap().success());

    let registry = WorkspaceRegistry::discover(&destination_root).unwrap();
    assert_eq!(registry.ids().collect::<Vec<_>>(), vec![id]);
    assert_eq!(
        registry
            .get(id)
            .unwrap()
            .run(|owner| Ok(owner.manifest().name.clone()))
            .await
            .unwrap(),
        "Portable"
    );
    assert_eq!(
        fs::read(
            destination_root
                .join(id.to_string())
                .join("projects/default/files/note.txt")
        )
        .unwrap(),
        b"portable data"
    );
    registry.close().unwrap();
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn creation_child_dies_after_marker() {
    let Some(root) = std::env::var_os("ETHOS_TEST_CREATION_ROOT") else {
        return;
    };
    let id = std::env::var("ETHOS_TEST_CREATION_ID").unwrap();
    let root = std::path::PathBuf::from(root);
    // Reproduce the first durable step of workspace creation in a separate process.
    let temporary = root.join(format!(".creating-{id}"));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&temporary)
        .unwrap();
    let mut marker = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temporary.join(".ethos-incomplete"))
        .unwrap();
    marker.write_all(b"ethos-workspace-create-v1\n").unwrap();
    marker.sync_all().unwrap();
    fs::File::open(&temporary).unwrap().sync_all().unwrap();
    fs::File::open(&root).unwrap().sync_all().unwrap();
    std::process::abort();
}

#[test]
fn startup_discards_creation_left_by_a_dead_process() {
    let base = std::env::temp_dir().join(format!("ewd-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let home = base.join("home");
    assert!(invoke(&home, &["init"]).status.success());
    network::assign_api_port(&home);
    let root = home.join("workspaces");
    let id = WorkspaceId::generate();
    let child = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("creation_child_dies_after_marker")
        .env("ETHOS_TEST_CREATION_ROOT", &root)
        .env("ETHOS_TEST_CREATION_ID", id.to_string())
        .output()
        .unwrap();
    assert!(!child.status.success());
    let temporary = root.join(format!(".creating-{id}"));
    assert!(temporary.exists());

    let mut owner = start(&home);
    wait_ready(&home, &mut owner);
    assert!(!temporary.exists());
    let status = invoke(&home, &["status", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["state"], "ready");
    assert_eq!(status["degraded"].as_array().unwrap().len(), 0);
    assert!(invoke(&home, &["stop"]).status.success());
    assert!(owner.0.wait().unwrap().success());
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn turn_recovery_precedes_api_binding_even_after_a_clean_stop() {
    use ethos_core::config::{OpenAiProvider, Provider};
    use ethos_domain::workspace::agent::AgentSpec;
    use rusqlite::Connection;

    let base = std::env::temp_dir().join(format!("ewr-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let home = base.join("home");
    assert!(invoke(&home, &["init"]).status.success());
    let port = network::assign_api_port(&home);
    let mut daemon = start(&home);
    wait_ready(&home, &mut daemon);
    assert!(invoke(&home, &["stop"]).status.success());
    assert!(daemon.0.wait().unwrap().success());

    let root = home.join("workspaces");
    let mut owner = WorkspaceOwner::create(&root, "Imported").unwrap();
    let id = owner.manifest().id;
    let agent = owner
        .create_agent(AgentSpec {
            name: "Agent".into(),
            model: "openai/model-1".into(),
            options: Default::default(),
            capabilities: Vec::new(),
        })
        .unwrap();
    let session = owner.create_session(None, agent.id).unwrap().id;
    owner
        .admit_turn(
            session,
            "key",
            "hello",
            &agent,
            &Provider::OpenAi(OpenAiProvider::default()),
        )
        .unwrap();
    owner.close().unwrap();

    let path = root.join(id.to_string()).join("workspace.sqlite");
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_recovery BEFORE INSERT ON session_events
         WHEN NEW.kind = 'turn_state' BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        )
        .unwrap();
    // A premature API bind would report an occupied port instead of the recovery failure.
    let occupied = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let failed = invoke(&home, &["run"]);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success());
    assert!(
        stderr.contains(&format!("turn recovery for workspace {id}")),
        "{stderr}"
    );
    drop(occupied);

    let db = Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("SELECT state FROM turns", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "queued"
    );
    db.execute_batch("DROP TRIGGER reject_recovery").unwrap();
    drop(db);

    let mut daemon = start(&home);
    wait_ready(&home, &mut daemon);
    let db =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let recovered: i64 = db.query_row(
        "SELECT count(*) FROM turns t JOIN sessions s ON s.id = t.session_id
         JOIN session_events e ON e.turn_id = t.id AND e.kind = 'turn_state'
         WHERE t.state = 'interrupted' AND t.terminal_cause = 'restart' AND s.active_turn_id IS NULL",
        [], |row| row.get(0)
    ).unwrap();
    assert_eq!(recovered, 1);
    drop(db);
    assert!(invoke(&home, &["stop"]).status.success());
    assert!(daemon.0.wait().unwrap().success());
    fs::remove_dir_all(base).unwrap();
}
