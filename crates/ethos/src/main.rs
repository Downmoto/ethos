mod cli;
mod control;
mod daemon;

use clap::Parser;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .json()
        .with_writer(std::io::stderr)
        .init();
    let cli = cli::Cli::parse();
    match execute(cli).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::from(match error.code {
                "invalid_request" | "invalid_config" | "restart_required" => 2,
                "instance_busy" | "unavailable" => 3,
                _ => 4,
            })
        }
    }
}

async fn execute(cli: cli::Cli) -> Result<(), ethos_core::Error> {
    use cli::{Command, ConfigCommand, MaintenanceCommand};
    let home = ethos_core::home::Home::resolve(cli.home.as_deref())?;
    match cli.command {
        Command::Init => home.initialise(),
        Command::Run => daemon::run(home).await,
        Command::Status { json } => show_status(&home, json).await,
        Command::Maintenance { command } => {
            let operation = match command {
                MaintenanceCommand::Enter => "maintenance_enter",
                MaintenanceCommand::Leave => "maintenance_leave",
            };
            let status = control::request(&home.path.join("run/control.sock"), operation).await?;
            println!("{}", status["state"].as_str().unwrap_or("unknown"));
            Ok(())
        }
        Command::Config {
            command: ConfigCommand::Check,
        } => {
            home.validate()?;
            ethos_core::config::load(&home.path.join("config.toml"))?;
            println!("configuration is valid");
            Ok(())
        }
        Command::Config {
            command: ConfigCommand::Show,
        } => {
            let data =
                match control::request(&home.path.join("run/control.sock"), "config_show").await {
                    Ok(data) => data,
                    Err(error) if error.code == "unavailable" => {
                        home.validate()?;
                        let _lock = home.lock().map_err(unreachable_owner)?;
                        let resolved =
                            ethos_core::config::load_with_sources(&home.path.join("config.toml"))?;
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
            Ok(())
        }
        Command::Reload => {
            let status = control::request(&home.path.join("run/control.sock"), "reload").await?;
            println!("config generation: {}", status["config_generation"]);
            Ok(())
        }
        _ => Err(ethos_core::Error::new(
            "unavailable",
            "instance command is being implemented",
        )),
    }
}

async fn show_status(home: &ethos_core::home::Home, json: bool) -> Result<(), ethos_core::Error> {
    let status = match control::request(&home.path.join("run/control.sock"), "status").await {
        Ok(status) => status,
        Err(error) if error.code == "unavailable" => {
            home.validate()?;
            let _lock = home.lock().map_err(unreachable_owner)?;
            let prior = ethos_core::state::inspect(&home.path.join("state.sqlite"))?;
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
                println!(
                    "degraded: {} ({})",
                    cause["service"].as_str().unwrap_or("unknown"),
                    cause["code"].as_str().unwrap_or("unknown")
                );
            }
        }
    }
    Ok(())
}

fn unreachable_owner(error: ethos_core::Error) -> ethos_core::Error {
    if error.code == "instance_busy" {
        ethos_core::Error::new(
            "unavailable",
            "instance owns the home but control is unreachable",
        )
    } else {
        error
    }
}
