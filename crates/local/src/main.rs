//! Obelisk cloud integrations for a local Obelisk server, so an app that uses them runs unchanged.
mod browser;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serves the `browser` integration of an app.toml, as the cloud does on `BROWSER_URL`.
    Browser(browser::Args),
    #[command(hide = true)]
    BrowserSandbox(browser::sandbox::Args),
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    match Cli::parse().command {
        Command::Browser(args) => browser::run(args).await,
        Command::BrowserSandbox(args) => std::process::exit(browser::sandbox::run(args).await?),
    }
}
