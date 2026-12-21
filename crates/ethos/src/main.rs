//! Host CLI dispatch and presentation of live or stopped instance state.

mod api;
mod are_service;
mod cli;
mod control;
mod daemon;
#[cfg(feature = "test-fixtures")]
#[path = "../tests/support/fixtures.rs"]
mod fixtures;
mod metadata_service;
mod model_inspection;
mod workspace_service;

use clap::Parser;
use ethos_core::{Error, ErrorCode, config::LogLevel, home::Home};
use std::io::Write;
use tracing_subscriber::filter::LevelFilter;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let cli = cli::Cli::parse();
    if !matches!(&cli.command, cli::Command::Run) {
        init_logging(LevelFilter::INFO);
    }
    match execute(cli).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::from(match error.code {
                ErrorCode::InvalidRequest
                | ErrorCode::NotFound
                | ErrorCode::StaleRevision
                | ErrorCode::InvalidConfig
                | ErrorCode::RestartRequired
                | ErrorCode::ContextOverflow
                | ErrorCode::IdempotencyConflict => 2,
                ErrorCode::InstanceBusy
                | ErrorCode::SessionBusy
                | ErrorCode::Unavailable
                | ErrorCode::SummaryFailed
                | ErrorCode::ProviderCredentialInvalid
                | ErrorCode::ProviderCredentialMissing
                | ErrorCode::WorkspaceOverloaded => 3,
                ErrorCode::CriticalFailure
                | ErrorCode::DeadlineExpired
                | ErrorCode::DependencyUnavailable => 4,
            })
        }
    }
}

fn init_logging(level: LevelFilter) {
    tracing_subscriber::fmt()
        .json()
        .with_max_level(level)
        .with_writer(std::io::stderr)
        .init();
}

fn logging_filter(level: LogLevel) -> LevelFilter {
    match level {
        LogLevel::Off => LevelFilter::OFF,
        LogLevel::Error => LevelFilter::ERROR,
        LogLevel::Warn => LevelFilter::WARN,
        LogLevel::Info => LevelFilter::INFO,
        LogLevel::Debug => LevelFilter::DEBUG,
        LogLevel::Trace => LevelFilter::TRACE,
    }
}

async fn execute(cli: cli::Cli) -> Result<(), Error> {
    use cli::{ApiCommand, Command, ConfigCommand, MaintenanceCommand};
    use control::Operation;
    let home = Home::resolve(cli.home.as_deref())?;
    match cli.command {
        Command::Init => home.initialise(),
        Command::Run => daemon::run(home).await,
        Command::Status { json } => show_status(&home, json).await,
        Command::Api(ApiCommand::Token(command)) => issue_token(&home, command).await,
        Command::Provider(cli::ProviderCommand::Credential(command)) => {
            change_provider_credential(&home, command).await
        }
        Command::Model(cli::ModelCommand::Inspect { model }) => {
            let report = model_inspection::inspect(&home, &model).await?;
            if report
                .get("catalogue_fetched_at")
                .is_some_and(serde_json::Value::is_null)
            {
                let action = if report["state"] == "stopped" {
                    "Start Ethos with `ethos run` to fetch it."
                } else {
                    "Run `ethos reload` to retry the fetch."
                };
                eprintln!(
                    "No usable Models.dev catalogue is available for this instance. {action}"
                );
            }
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            Ok(())
        }
        command @ (Command::Maintenance(_) | Command::Reload | Command::Stop) => {
            let operation = match command {
                Command::Maintenance(MaintenanceCommand::Enter) => Operation::MaintenanceEnter,
                Command::Maintenance(MaintenanceCommand::Leave) => Operation::MaintenanceLeave,
                Command::Reload => Operation::Reload,
                Command::Stop => Operation::Stop,
                _ => unreachable!(),
            };
            let status = control::request(&home.control_path(), operation.clone())
                .await?
                .ok_or_else(|| Error::unavailable("instance control socket is unreachable"))?;
            match operation {
                Operation::Reload => {
                    println!("config generation: {}", status["config_generation"]);
                    println!(
                        "metadata revision: {}",
                        status["model_metadata"]["revision"]
                            .as_str()
                            .unwrap_or("none")
                    );
                }
                Operation::Stop => println!("stopped"),
                _ => println!("{}", status["state"].as_str().unwrap_or("unknown")),
            }
            Ok(())
        }
        Command::Config(ConfigCommand::Check) => {
            home.validate()?;
            ethos_core::config::load(&home.config_path())?;
            println!("configuration is valid");
            Ok(())
        }
        Command::Config(ConfigCommand::Show) => show_config(&home).await,
    }
}

async fn issue_token(home: &Home, command: cli::TokenCommand) -> Result<(), Error> {
    use cli::TokenCommand;
    let operation = match command {
        TokenCommand::Create => control::Operation::ApiTokenCreate,
        TokenCommand::Rotate => control::Operation::ApiTokenRotate,
    };
    let token = match control::request(&home.control_path(), operation.clone()).await? {
        Some(data) => data["token"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::unavailable("control response is missing token"))?,
        None => {
            let _lock = lock_stopped(home)?;
            control::issue_token(&home.state_path(), operation)?
                .reveal()
                .to_owned()
        }
    };
    writeln!(std::io::stdout().lock(), "{token}").map_err(|_| {
        Error::unavailable(
            "API credential was committed but could not be printed; rotate to recover",
        )
    })
}

async fn show_config(home: &Home) -> Result<(), Error> {
    let data = match control::request(&home.control_path(), control::Operation::ConfigShow).await? {
        Some(data) => data,
        None => {
            // A stopped read holds the lock so a daemon cannot start mid-read.
            let _lock = lock_stopped(home)?;
            let resolved = ethos_core::config::load_with_sources(&home.config_path())?;
            control::config_data(&resolved)
        }
    };
    println!("home = {} ({})", home.path.display(), home.source.as_str());
    println!("schema_version = {} (file)", data["schema_version"]);
    println!(
        "logging.level = {} ({})",
        data["logging_level"].as_str().unwrap(),
        data["logging_source"].as_str().unwrap()
    );
    println!(
        "shutdown.grace_seconds = {} ({})",
        data["grace_seconds"],
        data["shutdown_source"].as_str().unwrap()
    );
    println!(
        "api.listen = {} ({})",
        data["api_listen"].as_str().unwrap(),
        data["api_source"].as_str().unwrap()
    );
    println!(
        "are.fallback_context_tokens = {} ({})",
        data["fallback_context_tokens"],
        data["fallback_context_source"].as_str().unwrap()
    );
    println!("openai = {}", data["openai"]);
    println!("ollama = {}", data["ollama"]);
    Ok(())
}

async fn show_status(home: &Home, json: bool) -> Result<(), Error> {
    let status = match control::request(&home.control_path(), control::Operation::Status).await? {
        Some(status) => status,
        None => {
            // A held lock with no reachable socket is an unavailable owner.
            let _lock = lock_stopped(home)?;
            let prior = ethos_core::state::inspect(&home.state_path())?;
            serde_json::json!({
                "instance_id": prior.instance_id,
                "run_generation": prior.run_generation,
                "config_generation": 0,
                "state": if prior.clean_shutdown { "stopped" } else { "failed" },
                "live": false,
                "ready": false,
                "admitting": false,
                "degraded": [],
                "clean_shutdown": prior.clean_shutdown,
            })
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&status).unwrap());
    } else {
        println!(
            "state: {}\ninstance: {}\nrun generation: {}\nready: {}\nadmitting: {}",
            status["state"].as_str().unwrap_or("unknown"),
            status["instance_id"].as_str().unwrap_or("unknown"),
            status["run_generation"],
            status["ready"],
            status["admitting"],
        );
        if let Some(clean) = status["clean_shutdown"].as_bool() {
            println!("last clean shutdown: {clean}");
        }
        if let Some(causes) = status["degraded"].as_array() {
            for cause in causes {
                let service = cause["service"].as_str().unwrap_or("unknown");
                let code = cause["code"].as_str().unwrap_or("unknown");
                if let Some(id) = cause["resource_id"].as_str() {
                    println!("degraded: {service} ({code}, {id})");
                } else {
                    println!("degraded: {service} ({code})");
                }
            }
        }
    }
    Ok(())
}

fn lock_stopped(home: &Home) -> Result<std::fs::File, Error> {
    home.validate()?;
    home.lock().map_err(|error| {
        if error.code == ErrorCode::InstanceBusy {
            Error::unavailable("instance owns the home but control is unreachable")
        } else {
            error
        }
    })
}

async fn change_provider_credential(
    home: &Home,
    command: cli::ProviderCredentialCommand,
) -> Result<(), Error> {
    use base64::prelude::*;
    use ethos_core::provider_credentials::MAX_BYTES;
    let operation = match command {
        cli::ProviderCredentialCommand::Set { id, token } => {
            let bytes = token.as_bytes();
            if bytes.is_empty() || bytes.len() > MAX_BYTES {
                return Err(Error::invalid_request(
                    "provider credential must contain 1 through 16384 bytes",
                ));
            }
            control::Operation::ProviderCredentialSet {
                id,
                credential: BASE64_STANDARD.encode(bytes),
            }
        }
        cli::ProviderCredentialCommand::Remove { id } => {
            control::Operation::ProviderCredentialRemove { id }
        }
    };
    if control::request(&home.control_path(), operation.clone())
        .await?
        .is_none()
    {
        let _lock = lock_stopped(home)?;
        ethos_core::config::load(&home.config_path())?;
        control::change_provider_credential(home, &operation)?;
    }
    println!("provider credential updated");
    Ok(())
}
