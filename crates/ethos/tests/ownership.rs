use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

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

#[test]
fn processes_own_homes_exclusively_and_release_after_exit() {
    let root = std::env::temp_dir().join(format!("ethos-ownership-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let first = root.join("first");
    let second = root.join("second");
    for home in [&first, &second] {
        assert!(command(home, "init").status().unwrap().success());
    }
    let mut first_owner = start(&first);
    let mut second_owner = start(&second);
    wait_owned(&first, &mut first_owner);
    wait_owned(&second, &mut second_owner);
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
