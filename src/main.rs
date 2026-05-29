use std::process::ExitCode;

use clap::Parser;
use tracing::error;
use tracing_subscriber::EnvFilter;

use open_source_bottlerocket::cli::Cli;

#[tokio::main]
async fn main() -> ExitCode {
    init_logging();

    let cli = Cli::parse();

    match open_source_bottlerocket::run(cli).await {
        Ok(result) => {
            // The snapshot ID is the only stdout output, so callers can
            // capture it: `SNAP=$(open-source-bottlerocket --config ...)`.
            println!("{}", result.snapshot_id);
            ExitCode::SUCCESS
        }
        Err(err) => {
            error!("{err:#}");
            ExitCode::FAILURE
        }
    }
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    // Logs go to stderr so stdout stays a clean channel for the snapshot ID.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
}
