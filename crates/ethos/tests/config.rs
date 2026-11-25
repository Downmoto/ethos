use std::fs;
use std::path::Path;
use std::process::Command;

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

    fs::write(home.join("config.toml"), "schema_version = 1\n").unwrap();
    let show = invoke(&home, &["config", "show"]);
    assert!(show.status.success());
    let output = String::from_utf8(show.stdout).unwrap();
    assert!(output.contains("logging.level = info (default)"));
    assert!(output.contains("shutdown.grace_seconds = 30 (default)"));

    fs::write(
        home.join("config.toml"),
        "schema_version = 1\nextra = true\n",
    )
    .unwrap();
    let check = invoke(&home, &["config", "check"]);
    assert_eq!(check.status.code(), Some(2));
    let error = String::from_utf8(check.stderr).unwrap();
    assert!(error.contains("config.toml"));
    assert!(error.contains("extra"));
    fs::remove_dir_all(home).unwrap();
}
