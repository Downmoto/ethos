//! Host CLI dispatch and presentation of live or stopped instance state.

mod api;
mod cli;
mod control;
mod daemon;
#[cfg(feature = "test-fixtures")]
#[path = "../tests/support/fixtures.rs"]
mod fixtures;
mod production_services;
mod workspace_service;
#[cfg(feature = "test-fixtures")]
use fixtures as service_catalog;
#[cfg(not(feature = "test-fixtures"))]
use production_services as service_catalog;

use clap::Parser;
use ethos_core::{ErrorCode, config::LogLevel, token::ApiToken};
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
                | ErrorCode::RestartRequired => 2,
                ErrorCode::InstanceBusy
                | ErrorCode::Unavailable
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

async fn execute(cli: cli::Cli) -> Result<(), ethos_core::Error> {
    use cli::{ApiCommand, Command, ConfigCommand, MaintenanceCommand};
    use control::Operation;
    let home = ethos_core::home::Home::resolve(cli.home.as_deref())?;
    match cli.command {
        Command::Init => home.initialise(),
        Command::Run => {
            let prepared = daemon::PreparedRun::acquire(home)?;
            init_logging(logging_filter(prepared.logging_level()));
            daemon::run(prepared).await
        }
        Command::Status { json } => show_status(&home, json).await,
        Command::Api {
            command: ApiCommand::Token { command },
        } => issue_token(&home, command).await,
        Command::Maintenance { command } => {
            let operation = match command {
                MaintenanceCommand::Enter => Operation::MaintenanceEnter,
                MaintenanceCommand::Leave => Operation::MaintenanceLeave,
            };
            let status = control::request(&home.control_path(), operation).await?;
            println!("{}", status["state"].as_str().unwrap_or("unknown"));
            Ok(())
        }
        Command::Config {
            command: ConfigCommand::Check,
        } => {
            home.validate()?;
            ethos_core::config::load(&home.config_path())?;
            println!("configuration is valid");
            Ok(())
        }
        Command::Config {
            command: ConfigCommand::Show,
        } => show_config(&home).await,
        Command::Reload => {
            let status = control::request(&home.control_path(), Operation::Reload).await?;
            println!("config generation: {}", status["config_generation"]);
            Ok(())
        }
        Command::Stop => {
            control::request(&home.control_path(), Operation::Stop).await?;
            println!("stopped");
            Ok(())
        }
    }
}

async fn issue_token(
    home: &ethos_core::home::Home,
    command: cli::TokenCommand,
) -> Result<(), ethos_core::Error> {
    use cli::TokenCommand;
    let operation = match command {
        TokenCommand::Create => control::Operation::ApiTokenCreate,
        TokenCommand::Rotate => control::Operation::ApiTokenRotate,
    };
    let token = match control::request_token(&home.control_path(), operation).await {
        Ok(Some(data)) => data["token"].as_str().map(str::to_owned).ok_or_else(|| {
            ethos_core::Error::new(ErrorCode::Unavailable, "control response is missing token")
        })?,
        Ok(None) => {
            home.validate()?;
            let _lock = home.lock().map_err(unreachable_owner)?;
            let token = ApiToken::generate()?;
            match command {
                TokenCommand::Create => {
                    ethos_core::state::create_api_credential(&home.state_path(), token.hash())?
                }
                TokenCommand::Rotate => {
                    ethos_core::state::rotate_api_credential(&home.state_path(), token.hash())?
                }
            }
            token.reveal().to_owned()
        }
        Err(error) => return Err(error),
    };
    writeln!(std::io::stdout().lock(), "{token}").map_err(|_| {
        ethos_core::Error::new(
            ErrorCode::Unavailable,
            "API credential was committed but could not be printed; rotate to recover",
        )
    })
}

async fn show_config(home: &ethos_core::home::Home) -> Result<(), ethos_core::Error> {
    let data = match control::request(&home.control_path(), control::Operation::ConfigShow).await {
        Ok(data) => data,
        Err(error) if error.code == ErrorCode::Unavailable => {
            // A stopped read holds the lock so a daemon cannot start mid-read.
            home.validate()?;
            let _lock = home.lock().map_err(unreachable_owner)?;
            let resolved = ethos_core::config::load_with_sources(&home.config_path())?;
            control::config_data(&resolved)
        }
        Err(error) => return Err(error),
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
    println!("providers = {}", data["providers"]);
    Ok(())
}

async fn show_status(home: &ethos_core::home::Home, json: bool) -> Result<(), ethos_core::Error> {
    let status = match control::request(&home.control_path(), control::Operation::Status).await {
        Ok(status) => status,
        Err(error) if error.code == ErrorCode::Unavailable => {
            // A held lock with no reachable socket is an unavailable owner.
            home.validate()?;
            let _lock = home.lock().map_err(unreachable_owner)?;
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
        Err(error) => return Err(error),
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

fn unreachable_owner(error: ethos_core::Error) -> ethos_core::Error {
    if error.code == ErrorCode::InstanceBusy {
        ethos_core::Error::new(
            ErrorCode::Unavailable,
            "instance owns the home but control is unreachable",
        )
    } else {
        error
    }
}
