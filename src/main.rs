#![forbid(unsafe_code)]

use std::fs::OpenOptions;
use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use genai_top::cli::{Cli, Command, run};
use genai_top::error::AppError;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing(&cli);

    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let code = err.exit_code();
            if !matches!(err, AppError::BudgetViolation) {
                eprintln!("error: {err}");
            }
            ExitCode::from(code)
        }
    }
}

/// Suppresses stderr tracing in interactive TUI mode (logging only if `GENAI_TOP_LOG_FILE` is set)
/// so diagnostic output never corrupts the alternate screen (Amendment 6).
fn init_tracing(cli: &Cli) {
    if cli.is_interactive_tui() {
        if let Ok(log_path) = std::env::var("GENAI_TOP_LOG_FILE")
            && !log_path.trim().is_empty()
            && let Ok(file) = OpenOptions::new().create(true).append(true).open(log_path)
        {
            let filter =
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file))
                .try_init();
        }
        return;
    }

    let default_level = match cli.command {
        Some(Command::Serve(_)) => "info",
        _ => "warn",
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
