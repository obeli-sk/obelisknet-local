//! Obelisk cloud integrations for a local Obelisk server, so an app that uses them runs unchanged.
mod browser;
mod sql;

use clap::{Parser, Subcommand};

// Short git commit, from the flake revision or `git` in build.rs.
const GIT_SHA: &str = match option_env!("OBELISKNET_LOCAL_GIT_SHA") {
    Some(sha) => sha,
    None => "",
};
const GIT_SHA_OPEN: &str = if GIT_SHA.is_empty() { "" } else { " (" };
const GIT_SHA_CLOSE: &str = if GIT_SHA.is_empty() { "" } else { ")" };
const LONG_VERSION: &str = const_format::concatcp!(
    env!("CARGO_PKG_VERSION"),
    GIT_SHA_OPEN,
    GIT_SHA,
    GIT_SHA_CLOSE
);

#[derive(Parser)]
#[command(version = LONG_VERSION, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serves the `browser` integration of an app.toml, as the cloud does on `BROWSER_URL`.
    Browser(browser::Args),
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    BrowserSandbox(browser::sandbox::Args),
    /// Serves the `sql` integration of an app.toml from a local SQLite file, as the cloud does on
    /// its `DATABASE_URL`.
    Sql(sql::Args),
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
        #[cfg(target_os = "linux")]
        Command::BrowserSandbox(args) => std::process::exit(browser::sandbox::run(args).await?),
        Command::Sql(args) => sql::run(args).await,
    }
}
