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
    Api {
        #[command(subcommand)]
        command: ApiCommand,
    },
    Provider {
        #[command(subcommand)]
        command: ProviderCommand,
    },
    Model {
        #[command(subcommand)]
        command: ModelCommand,
    },
    Reload,
    Maintenance {
        #[command(subcommand)]
        command: MaintenanceCommand,
    },
    Stop,
}

#[derive(Subcommand)]
pub enum ModelCommand {
    Inspect {
        #[arg(value_name = "PROVIDER/MODEL")]
        model: String,
    },
}

/// Configuration inspection commands.
#[derive(Subcommand)]
pub enum ConfigCommand {
    Check,
    Show,
}

/// Host-only API administration commands.
#[derive(Subcommand)]
pub enum ApiCommand {
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
}

/// Changes to the one active instance API credential.
#[derive(Clone, Copy, Subcommand)]
pub enum TokenCommand {
    Create,
    Rotate,
}

/// Admission-gate transitions for a running instance.
#[derive(Subcommand)]
pub enum MaintenanceCommand {
    Enter,
    Leave,
}

/// Host-only provider credential administration.
#[derive(Subcommand)]
pub enum ProviderCommand {
    Credential {
        #[command(subcommand)]
        command: ProviderCredentialCommand,
    },
}

#[derive(Subcommand)]
pub enum ProviderCredentialCommand {
    Set { id: String, token: String },
    Remove { id: String },
}
