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
        _ => Err(ethos_core::Error::new(
            "unavailable",
            "instance command is being implemented",
        )),
    }
}
