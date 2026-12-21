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
    #[command(subcommand)]
    Config(ConfigCommand),
    #[command(subcommand)]
    Api(ApiCommand),
    #[command(subcommand)]
    Provider(ProviderCommand),
    #[command(subcommand)]
    Model(ModelCommand),
    Reload,
    #[command(subcommand)]
    Maintenance(MaintenanceCommand),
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
    #[command(subcommand)]
    Token(TokenCommand),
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
    #[command(subcommand)]
    Credential(ProviderCredentialCommand),
}

#[derive(Subcommand)]
pub enum ProviderCredentialCommand {
    Set { id: String, token: String },
    Remove { id: String },
}
