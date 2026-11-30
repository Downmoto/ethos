use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

fn fixture() -> PathBuf {
    std::env::temp_dir().join(format!("ethos-cli-{}", std::process::id()))
}

#[test]
fn home_argument_overrides_environment_and_init_is_idempotent() {
    let root = fixture();
    fs::create_dir(&root).unwrap();
    let explicit = root.join("explicit");
    let env_home = root.join("environment");
    let binary = env!("CARGO_BIN_EXE_ethos");
    for _ in 0..2 {
        let output = Command::new(binary)
            .env("ETHOS_HOME", &env_home)
            .args(["--home", explicit.to_str().unwrap(), "init"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(explicit.join("state.sqlite").exists());
    assert!(!env_home.exists());
    let output = Command::new(binary)
        .env("ETHOS_HOME", &env_home)
        .arg("init")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(env_home.join("state.sqlite").exists());
    let default_home = root.join(".ethos");
    let output = Command::new(binary)
        .env_remove("ETHOS_HOME")
        .env("HOME", &root)
        .arg("init")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(default_home.join("state.sqlite").exists());
    let first_id = ethos_core::state::inspect(&explicit.join("state.sqlite"))
        .unwrap()
        .instance_id;
    let second_id = ethos_core::state::inspect(&env_home.join("state.sqlite"))
        .unwrap()
        .instance_id;
    assert_ne!(first_id, second_id);
    assert_eq!(
        fs::metadata(&explicit).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(!explicit.join("run/control.sock").exists());
    fs::remove_dir_all(root).unwrap();
}
