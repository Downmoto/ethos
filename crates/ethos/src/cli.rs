use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Ethos instance administration")]
pub struct Cli {
    #[arg(long, global = true, value_name = "PATH")]
    pub home: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    Init,
    Run,
    Status {
        #[arg(long)]
        json: bool,
    },
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    Reload,
    Maintenance {
        #[command(subcommand)]
        command: MaintenanceCommand,
    },
    Stop,
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    Check,
    Show,
}

#[derive(Subcommand)]
pub enum MaintenanceCommand {
    Enter,
    Leave,
}
