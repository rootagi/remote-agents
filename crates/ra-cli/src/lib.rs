pub mod acp_bridge;
pub mod broker;
pub mod cli;
pub mod client;
pub mod doctor;
pub mod exec;
pub mod gateway;
pub mod mesh;
pub mod orchestrator;
pub mod race;
pub mod secrets;
pub mod teleport;
pub mod teleport_history;
pub mod tui;
pub mod ui;

use clap::Parser;
use cli::Cli;
use ra_config::{ConfigError, SecretVaultError};
use ra_proto::WireError;
use ra_ssh::bootstrap::BootstrapError;
use ra_ssh::{SshError, config::SshConfigError};
use tracing_subscriber::EnvFilter;

pub async fn run_cli() {
    let cli = Cli::parse();

    let level = if cli.verbose { "debug" } else { "warn" };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(level))
        .with_writer(std::io::stderr)
        .try_init();

    if let Err(err) = Box::pin(orchestrator::execute(cli)).await {
        if let Some(exec_err) = err.downcast_ref::<exec::ExecExitError>() {
            if !exec_err.already_reported {
                eprintln!("Error: {exec_err}");
            }
            std::process::exit(i32::from(exec_err.code));
        }
        eprintln!("Error: {err:#}");
        std::process::exit(i32::from(exit_code_for_error(&err)));
    }
}

#[must_use]
pub fn exit_code_for_error(err: &anyhow::Error) -> u8 {
    if let Some(exec_err) = err.downcast_ref::<exec::ExecExitError>() {
        return exec_err.code;
    }
    if err.downcast_ref::<ConfigError>().is_some() {
        return 2;
    }
    if err.downcast_ref::<SshError>().is_some() || err.downcast_ref::<SshConfigError>().is_some() {
        return 10;
    }
    if err.downcast_ref::<BootstrapError>().is_some() {
        return 11;
    }
    if err.downcast_ref::<SecretVaultError>().is_some() {
        return 12;
    }
    if let Some(wire) = err.downcast_ref::<WireError>() {
        return wire.code.exit_code();
    }
    1
}
