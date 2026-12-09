//! OxideGram: High-performance, secure, and extensible Telegram automation client in Rust.
//!
//! Entry point for CLI commands and interactive terminal interface.

mod application;
mod domain;
mod errors;
mod infrastructure;
mod presentation;

use application::bot_execution::AppPorts;
use clap::Parser;
use errors::{OxideError, format_error_chain};
use infrastructure::crypto::HardwareMasterKeyProvider;
use infrastructure::logging::{LogVerbosity, initialize_logger};
use infrastructure::runtime_adapter::{
    LuaSimulatorGateway, LuaSyntaxValidator, OxideRuntimeGateway,
};
use infrastructure::script_catalog::FileSystemScriptCatalog;
use infrastructure::session_repository::OxideConfig;
use presentation::cli::{Cli, Commands};
use presentation::console::OxideConsole;
use presentation::handlers::{
    run_check, run_direct_bot, run_multi_cluster, run_session_command, run_simulator,
    run_template_command,
};
use presentation::menus::run_interactive_menu;
use std::process::ExitCode;
use std::sync::Arc;
use tracing::{error, info};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            e.exit();
        }
    };

    let verbosity = if cli.verbose {
        LogVerbosity::Verbose
    } else if cli.quiet {
        LogVerbosity::Quiet
    } else {
        LogVerbosity::Normal
    };

    let _guard = match initialize_logger(verbosity) {
        Ok(guard) => guard,
        Err(error) => {
            eprintln!(
                "Failed to initialize logging: {}",
                format_error_chain(&error)
            );
            return ExitCode::FAILURE;
        }
    };

    info!(version = env!("CARGO_PKG_VERSION"), "OxideGram started");
    match run(cli).await {
        Ok(()) => {
            info!("OxideGram stopped normally");
            ExitCode::SUCCESS
        }
        Err(error) => {
            let error_chain = format_error_chain(&error);
            error!(error = %error_chain, "OxideGram stopped with an error");
            eprintln!("Error: {error_chain}");
            eprintln!(
                "Details were written to data/logs/. Set --verbose or OXIDEGRAM_LOG=debug for verbose logs."
            );
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), OxideError> {
    let console = Arc::new(OxideConsole::new());
    let mut config = OxideConfig::default();
    config.load().await?;

    let validator = Arc::new(config.validator());
    let key_provider = HardwareMasterKeyProvider::new(console.clone(), cli.password.clone())
        .with_validator(validator);
    let gateway = OxideRuntimeGateway::new(console.clone());
    let catalog = FileSystemScriptCatalog::default();
    let syntax = LuaSyntaxValidator;
    let simulator = LuaSimulatorGateway::new(console.clone());

    let mut ports = AppPorts {
        sessions: &mut config,
        key_provider: &key_provider,
        gateway: &gateway,
        catalog: &catalog,
        syntax: &syntax,
        simulator: &simulator,
    };

    match cli.command {
        Some(Commands::Run { bot, session }) => {
            run_direct_bot(&console, &mut ports, &bot, session.as_deref()).await
        }
        Some(Commands::Sim { bot }) => {
            let script_path = bot.as_deref().and_then(|p| p.to_str());
            run_simulator(&console, &ports, script_path).await
        }
        Some(Commands::Check { bot }) => run_check(&console, &ports, bot.as_deref()).await,
        Some(Commands::Cluster { bots }) => run_multi_cluster(&console, &mut ports, bots).await,
        Some(Commands::Session { action }) => {
            run_session_command(&console, &mut ports, action).await
        }
        Some(Commands::Template { action }) => {
            run_template_command(&console, &catalog, action).await
        }
        None => run_interactive_menu(&console, &mut ports).await,
    }
}
