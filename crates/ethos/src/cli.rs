//! Clap definitions for instance administration commands.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// Top-level command and optional home selection.
#[derive(Parser)]
#[command(version, about = "Ethos instance administration")]
pub struct Cli {
    #[arg(long, global = true, value_name = "PATH")]
    pub home: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

/// Commands accepted by the 0.1 binary.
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

/// Configuration inspection commands.
#[derive(Subcommand)]
pub enum ConfigCommand {
    Check,
    Show,
}

/// Admission-gate transitions for a running instance.
#[derive(Subcommand)]
pub enum MaintenanceCommand {
    Enter,
    Leave,
}
