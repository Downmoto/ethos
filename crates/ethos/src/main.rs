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
                "invalid_request" | "invalid_config" => 2,
                "instance_busy" | "unavailable" => 3,
                _ => 4,
            })
        }
    }
}

async fn execute(cli: cli::Cli) -> Result<(), ethos_core::Error> {
    use cli::{Command, ConfigCommand};
    let home = ethos_core::home::Home::resolve(cli.home.as_deref())?;
    match cli.command {
        Command::Init => home.initialise(),
        Command::Run => daemon::run(home).await,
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
            home.validate()?;
            let _lock = home.lock()?;
            let resolved = ethos_core::config::load_with_sources(&home.path.join("config.toml"))?;
            println!("home = {} ({})", home.path.display(), home.source.as_str());
            println!("schema_version = {} (file)", resolved.config.schema_version);
            println!(
                "logging.level = {} ({})",
                resolved.config.logging.level, resolved.logging_source
            );
            println!(
                "shutdown.grace_seconds = {} ({})",
                resolved.config.shutdown.grace_seconds, resolved.shutdown_source
            );
            Ok(())
        }
        _ => Err(ethos_core::Error::new(
            "unavailable",
            "instance command is being implemented",
        )),
    }
}
