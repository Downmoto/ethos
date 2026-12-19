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
                "ETHOS_TEST_OLLAMA",
                behaviour.strip_prefix("discovery-").unwrap_or("valid"),
            )
            .env("ETHOS_TEST_OLLAMA_REQUESTS", home.join("provider-requests"))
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

fn inspect(home: &Path, model: &str) -> serde_json::Value {
    let output = invoke(home, &["model", "inspect", model]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn stopped_inspection_uses_only_caches_and_identifies_assumptions_and_prices() {
    use ethos_core::{
        home::{Home, Source},
        metadata_cache::{self, CachedMetadata},
    };
    let path = init_home();
    let home = Home {
        path: path.clone(),
        source: Source::Argument,
    };
    let output = invoke(&path, &["model", "inspect", "openai/unknown/model"]);
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(
            "No usable Models.dev catalogue is available for this instance. Start Ethos with `ethos run` to fetch it."
        )
    );
    let empty: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(empty["model"], "unknown/model");
    assert_eq!(empty["state"], "stopped");
    assert_eq!(empty["refresh_observation"], "not_checked_while_stopped");
    assert_eq!(empty["limits"]["fallback"]["tokens"], 128000);
    assert_eq!(empty["limits"]["fallback"]["source"], "default");
    assert_eq!(empty["budget"]["output_tokens"], 1024);
    assert_eq!(empty["budget"]["input_budget_tokens"], 114176);
    assert_eq!(empty["budget"]["estimator_name"], "utf8_bytes");
    let mini = inspect(&path, "openai/gpt-5.4-mini");
    assert_eq!(mini["budget"]["estimator_name"], "utf8_bytes");
    assert_eq!(mini["budget"]["estimator_version"], 2);
    assert_eq!(empty["pricing_selection"], "unknown");
    assert!(empty["pricing_tier"].is_null());
    assert!(!path.join("cache").exists());
    for model in ["openai", "openai/", "/model", "google/model"] {
        assert_eq!(
            invoke(&path, &["model", "inspect", model]).status.code(),
            Some(2)
        );
    }

    let cached = CachedMetadata::new(
        include_bytes!("../../model_provider/tests/fixtures/models-dev-sample.json").to_vec(),
        Some("\"inspect\"".into()),
        123,
    )
    .unwrap();
    metadata_cache::save(&home, &cached).unwrap();
    let cache_path = path.join("cache/model-metadata/models.dev.json");
    let original = fs::read(&cache_path).unwrap();
    let output = invoke(&path, &["model", "inspect", "openai/gpt-4o"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let known: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(known["limits"]["input_ceiling_tokens"].is_null());
    assert_eq!(known["limits"]["output_ceiling_tokens"], 16384);
    assert_eq!(known["limits"]["context_window"]["tokens"], 128000);
    assert_eq!(known["limits"]["context_window"]["source"], "catalogue");
    assert_eq!(known["limits"]["catalogue_revision"], cached.revision());
    assert_eq!(known["catalogue_fetched_at"], 123);
    assert_eq!(known["pricing_selection"], "request_dependent");
    assert!(known["pricing_tier"].is_null());
    assert_eq!(
        known["limits"]["catalogue_entry"]["prices"]["multipliers"][0]["factor"]["text"],
        1.7
    );
    assert_eq!(fs::read(&cache_path).unwrap(), original);
    fs::write(&cache_path, b"{broken").unwrap();
    let corrupt = inspect(&path, "openai/gpt-4o");
    assert_eq!(
        corrupt["limits"]["catalogue_refresh_error"],
        "invalid_config"
    );
    assert_eq!(corrupt["limits"]["fallback"]["tokens"], 128000);
    assert_eq!(fs::read(&cache_path).unwrap(), b"{broken");
    let config_path = path.join("config.toml");
    let initial = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        format!("{initial}\n[are]\nfallback_context_tokens=1\n"),
    )
    .unwrap();
    let tiny = inspect(&path, "openai/unknown");
    assert_eq!(tiny["limits"]["fallback"]["tokens"], 1);
    assert!(tiny["budget"].is_null());
    assert_eq!(tiny["budget_error"]["code"], "context_overflow");
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn runtime_inspection_uses_active_config_and_first_use_discovery_then_stopped_cache() {
    let home = init_home();
    let mut owner = start(&home, "valid");
    wait_ready(&home, &mut owner);
    let config = home.join("config.toml");
    let initial = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("{initial}\n[are]\nfallback_context_tokens=64000\n"),
    )
    .unwrap();
    let remote = inspect(&home, "openai/unknown");
    assert_eq!(remote["state"], "running");
    assert_eq!(remote["limits"]["fallback"]["tokens"], 128000);
    assert_eq!(remote["limits"]["fallback"]["source"], "default");
    assert!(invoke(&home, &["reload"]).status.success());
    let reloaded = inspect(&home, "openai/unknown");
    assert_eq!(reloaded["limits"]["fallback"]["tokens"], 64000);
    assert_eq!(reloaded["limits"]["fallback"]["source"], "file");
    assert!(
        invoke(
            &home,
            &[
                "provider",
                "credential",
                "set",
                "ollama",
                "inspection-secret"
            ]
        )
        .status
        .success()
    );
    let local = inspect(&home, "ollama/namespace/model:tag");
    assert!(!local.to_string().contains("inspection-secret"));
    assert_eq!(local["model"], "namespace/model:tag");
    assert_eq!(local["limits"]["context_window"]["tokens"], 4096);
    assert_eq!(
        local["limits"]["context_window"]["source"],
        "provider_observation"
    );
    assert_eq!(local["budget"]["output_tokens"], 1024);
    assert_eq!(local["budget"]["input_budget_tokens"], 2662);
    assert_eq!(
        fs::read_to_string(home.join("provider-requests")).unwrap(),
        "namespace/model:tag\n"
    );
    assert_eq!(
        inspect(&home, "ollama/namespace/model:tag")["limits"],
        local["limits"]
    );
    assert!(invoke(&home, &["stop"]).status.success());
    wait_exit(&mut owner);
    let stopped = inspect(&home, "ollama/namespace/model:tag");
    assert_eq!(stopped["limits"], local["limits"]);
    assert_eq!(stopped["budget"], local["budget"]);
    assert_eq!(
        fs::read_to_string(home.join("provider-requests")).unwrap(),
        "namespace/model:tag\n"
    );
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn fallback_configuration_reloads_with_source_and_preserves_valid_active_values() {
    let home = init_home();
    let mut owner = start(&home, "valid");
    wait_ready(&home, &mut owner);
    assert!(
        String::from_utf8_lossy(&invoke(&home, &["config", "show"]).stdout)
            .contains("are.fallback_context_tokens = 128000 (default)")
    );
    let path = home.join("config.toml");
    let initial = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        format!("{initial}\n[are]\nfallback_context_tokens=64000\n"),
    )
    .unwrap();
    assert!(invoke(&home, &["reload"]).status.success());
    assert!(
        String::from_utf8_lossy(&invoke(&home, &["config", "show"]).stdout)
            .contains("are.fallback_context_tokens = 64000 (file)")
    );
    fs::write(
        &path,
        format!("{initial}\n[are]\nfallback_context_tokens=0\n"),
    )
    .unwrap();
    assert_eq!(invoke(&home, &["reload"]).status.code(), Some(2));
    assert_eq!(status(&home)["config_generation"], 1);
    assert!(
        String::from_utf8_lossy(&invoke(&home, &["config", "show"]).stdout)
            .contains("are.fallback_context_tokens = 64000 (file)")
    );
    fs::write(&path, format!("{initial}\n[are]\n")).unwrap();
    assert!(invoke(&home, &["reload"]).status.success());
    assert!(
        String::from_utf8_lossy(&invoke(&home, &["config", "show"]).stdout)
            .contains("are.fallback_context_tokens = 128000 (default)")
    );
    assert!(invoke(&home, &["stop"]).status.success());
    wait_exit(&mut owner);
    fs::remove_dir_all(home).unwrap();
}

fn save_model_references(home: &Path) {
    use ethos_domain::workspace::{agent::AgentSpec, owner::WorkspaceOwner};
    for name in ["one", "two"] {
        let mut workspace = WorkspaceOwner::create(&home.join("workspaces"), name).unwrap();
        for (name, model) in [
            ("local", "ollama/namespace/model:tag"),
            ("same", "ollama/namespace/model:tag"),
            ("remote", "openai/unknown-model"),
        ] {
            workspace
                .create_agent(AgentSpec {
                    name: name.into(),
                    model: model.into(),
                    options: Default::default(),
                    capabilities: Vec::new(),
                })
                .unwrap();
        }
        workspace.close().unwrap();
    }
}

#[test]
fn saved_models_are_deduplicated_refreshed_and_retained_after_failed_discovery() {
    let home = init_home();
    save_model_references(&home);
    let mut owner = start(&home, "discovery-sequence");
    let original = wait_ready(&home, &mut owner);
    let providers = original["model_metadata"]["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0]["model"], "namespace/model:tag");
    assert_eq!(providers[0]["metadata"]["observed_context_tokens"], 4096);
    assert_eq!(
        fs::read_to_string(home.join("provider-requests")).unwrap(),
        "namespace/model:tag\n"
    );

    let partial = invoke(&home, &["reload"]);
    assert_eq!(partial.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&partial.stderr)
            .contains("catalogue refreshed; provider refresh failed")
    );
    let stale = status(&home);
    assert_eq!(stale["state"], "degraded");
    assert!(stale["model_metadata"]["refresh_error"].is_null());
    assert_eq!(
        stale["model_metadata"]["providers"][0]["revision"],
        providers[0]["revision"]
    );
    assert_eq!(
        stale["model_metadata"]["providers"][0]["refresh_error"],
        "unavailable"
    );

    assert!(invoke(&home, &["reload"]).status.success());
    let changed = status(&home);
    assert_eq!(changed["state"], "ready");
    assert_eq!(
        changed["model_metadata"]["providers"][0]["metadata"]["observed_context_tokens"],
        2048
    );
    assert_ne!(
        changed["model_metadata"]["providers"][0]["revision"],
        providers[0]["revision"]
    );
    assert!(invoke(&home, &["stop"]).status.success());
    wait_exit(&mut owner);

    let mut owner = start(&home, "discovery-offline");
    let offline = wait_ready(&home, &mut owner);
    assert_eq!(offline["state"], "degraded");
    assert_eq!(
        offline["model_metadata"]["providers"][0]["revision"],
        changed["model_metadata"]["providers"][0]["revision"]
    );
    assert!(invoke(&home, &["stop"]).status.success());
    wait_exit(&mut owner);
    fs::remove_file(home.join("provider-requests")).unwrap();

    let mut owner = start(&home, "discovery-slow");
    wait_for(&home, || home.join("provider-requests").exists());
    assert!(
        Command::new("kill")
            .args(["-TERM", &owner.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    wait_exit(&mut owner);
    assert_eq!(status(&home)["clean_shutdown"], true);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn catalogue_and_provider_failures_are_independent_without_prior_caches() {
    for behaviour in ["offline", "discovery-offline"] {
        let home = init_home();
        save_model_references(&home);
        let mut owner = start(&home, behaviour);
        let state = wait_ready(&home, &mut owner);
        assert_eq!(state["state"], "degraded");
        let metadata = &state["model_metadata"];
        if behaviour == "offline" {
            assert!(metadata["revision"].is_null());
            assert_eq!(metadata["refresh_error"], "unavailable");
            assert!(metadata["providers"][0]["revision"].is_string());
            assert!(metadata["provider_refresh_error"].is_null());
            let output = invoke(&home, &["model", "inspect", "openai/fixture"]);
            assert!(output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("Run `ethos reload` to retry the fetch.")
            );
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["limits"]["catalogue_refresh_error"], "unavailable");
        } else {
            assert!(metadata["revision"].is_string());
            assert!(metadata["providers"][0]["revision"].is_null());
            assert_eq!(metadata["provider_refresh_error"], "unavailable");
        }
        assert!(invoke(&home, &["stop"]).status.success());
        wait_exit(&mut owner);
        fs::remove_dir_all(home).unwrap();
    }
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
    let path = home.join("cache/model-metadata/models.dev.json");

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
    assert!(String::from_utf8_lossy(&partial.stderr).contains("active catalogue revision: none"));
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

#[test]
fn slow_initial_cache_write_allows_readiness_and_publishes_after_persistence() {
    let home = init_home();
    let config = home.join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        text.replace("grace_seconds = 30", "grace_seconds = 2"),
    )
    .unwrap();
    let mut owner = start(&home, "startup-save-block");
    let initial = wait_ready(&home, &mut owner);
    let cache = home.join("cache/model-metadata/models.dev.json");
    assert_eq!(initial["state"], "degraded");
    assert_eq!(initial["model_metadata"]["startup_refresh_pending"], true);
    assert!(!cache.exists());
    let fallback = inspect(&home, "openai/fixture");
    assert_eq!(fallback["limits"]["fallback"]["tokens"], 128000);
    assert_eq!(
        fallback["limits"]["catalogue_refresh_error"],
        "deadline_expired"
    );
    assert!(!cache.exists());

    fs::write(home.join("metadata-save-entered.release"), b"release").unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let current = status(&home);
        if current["state"] == "ready" {
            assert_eq!(current["model_metadata"]["startup_refresh_pending"], false);
            assert!(current["model_metadata"]["revision"].is_string());
            assert!(cache.is_file());
            break;
        }
        assert!(Instant::now() < deadline, "{current}");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(invoke(&home, &["stop"]).status.success());
    wait_exit(&mut owner);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn prepared_requests_keep_their_resolved_budgets_across_daemon_reload() {
    use are::{budget, limits};
    use ethos_core::{
        config::ValueSource,
        home::{Home, Source},
        metadata::ModelMetadataSnapshot,
        metadata_cache,
    };
    use ethos_domain::workspace::{
        agent::AgentSpec,
        owner::WorkspaceOwner,
        request::{Purpose, RequestSnapshot},
        turn::{TurnAdmission, TurnUpdate},
    };
    use model_provider::{
        generation::{Message, ModelRequest},
        provider::Provider,
    };

    let home = Home {
        path: init_home(),
        source: Source::Argument,
    };
    let mut daemon = start(&home.path, "reload-delayed");
    let initial = wait_ready(&home.path, &mut daemon);

    // Keep the test writer outside the running daemon's workspace registry.
    let root = Home {
        path: init_home(),
        source: Source::Argument,
    };
    let mut workspace = WorkspaceOwner::create(&root.workspaces_path(), "Budget").unwrap();
    let path = root
        .workspaces_path()
        .join(workspace.manifest().id.to_string())
        .join("workspace.sqlite");
    let agent = workspace
        .create_agent(AgentSpec {
            name: "Budget".into(),
            model: "openai/fixture".into(),
            options: Default::default(),
            capabilities: Vec::new(),
        })
        .unwrap();
    let provider = Provider::OpenAi(Default::default());
    let input = "hello 🦫";
    let mut prepare = || {
        let metadata = ModelMetadataSnapshot {
            catalogue: metadata_cache::load(&home).unwrap().map(Into::into),
            ..Default::default()
        };
        let limits = limits::resolve(
            &provider,
            "fixture",
            &metadata,
            128000,
            ValueSource::Default,
        )
        .unwrap();
        let budget = budget::resolve(&limits, &agent.spec.options, [input]).unwrap();
        let generation = provider
            .prepare_generation(&ModelRequest {
                model: "fixture".into(),
                messages: vec![Message::User(input.into())],
                max_output_tokens: Some(budget.output_tokens),
                temperature: None,
                tools: vec![],
            })
            .unwrap();
        let session = workspace.create_session(None, agent.id).unwrap().id;
        let TurnAdmission::Created(turn) = workspace
            .admit_turn(session, "key", input, &agent, &provider)
            .unwrap()
        else {
            panic!("expected a new turn");
        };
        workspace
            .update_turn(session, turn, TurnUpdate::Prepare(input))
            .unwrap();
        workspace
            .prepare_request(
                session,
                turn,
                RequestSnapshot {
                    assembly: None,
                    purpose: Purpose::Generation,
                    generation: &generation,
                    sources: &[],
                    budget: &serde_json::to_value(&budget).unwrap(),
                    input_tokens_estimate: budget.check_input([input]).unwrap(),
                    metadata: &metadata,
                },
            )
            .unwrap()
    };
    let first = prepare();
    assert!(invoke(&home.path, &["reload"]).status.success());
    let refreshed = status(&home.path);
    let second = prepare();
    workspace.close().unwrap();
    assert!(invoke(&home.path, &["stop"]).status.success());
    wait_exit(&mut daemon);

    let db = rusqlite::Connection::open(path).unwrap();
    let stored = |id: &str| {
        let (json, revision, estimate): (String, String, u64) = db
            .query_row(
                "SELECT c.budget_json, r.metadata_revision, r.input_tokens_estimate
             FROM model_requests r JOIN context_snapshots c ON c.request_id = r.id
             WHERE r.id = ?1 AND r.state = 'prepared'",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let budget: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(budget["limits"]["catalogue_revision"], revision);
        assert_eq!(budget["estimator_name"], "utf8_bytes");
        assert_eq!(budget["estimator_version"], 2);
        assert_eq!(budget["required_input_estimate"], estimate);
        assert_eq!(estimate, input.len().div_ceil(4) as u64 + 5);
        assert_eq!(budget["output_tokens"], 1024);

        budget
    };
    let before = stored(&first);
    let after = stored(&second);
    assert_eq!(
        before["limits"]["catalogue_revision"],
        initial["model_metadata"]["revision"]
    );
    assert_eq!(
        after["limits"]["catalogue_revision"],
        refreshed["model_metadata"]["revision"]
    );
    assert_ne!(
        before["limits"]["catalogue_revision"],
        after["limits"]["catalogue_revision"]
    );
    assert_eq!(before["limits"]["fallback"]["source"], "default");
    assert_eq!(before["limits"]["context_window"]["source"], "fallback");
    assert_eq!(before["safety_margin_tokens"], 12800);
    assert_eq!(before["input_budget_tokens"], 128000 - 1024 - 12800);
    assert!(after["limits"]["fallback"].is_null());
    assert_eq!(after["limits"]["input_ceiling_tokens"], 4096);
    assert_eq!(after["safety_margin_tokens"], 410);
    assert_eq!(after["input_budget_tokens"], 4096 - 1024 - 410);
    drop(db);
    fs::remove_dir_all(root.path).unwrap();
    fs::remove_dir_all(home.path).unwrap();
}
