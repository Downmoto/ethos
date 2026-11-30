use ethos_domain::workspace::{owner::WorkspaceOwner, registry::WorkspaceRegistry};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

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
        let output = invoke(home, &["status", "--json"]);
        if output.status.success() {
            let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            if status["ready"] == true {
                return;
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

#[test]
fn clean_workspace_copy_keeps_id_and_data_in_another_instance() {
    let base = std::env::temp_dir().join(format!("ew-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    let source = base.join("source");
    let destination = base.join("destination");
    for home in [&source, &destination] {
        assert!(invoke(home, &["init"]).status.success());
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
    assert_eq!(registry.get(id).unwrap().manifest().name, "Portable");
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
