//! Obelisk cloud integrations for a local Obelisk server, so an app that uses them runs unchanged.
mod browser;
mod llm;
mod sql;

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use futures_util::{StreamExt as _, stream::FuturesUnordered};
use std::{collections::BTreeSet, future::Future, path::PathBuf, pin::Pin};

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
    /// Serves every integration in app.toml's `[cloud.integrations]` that runs locally: `browser`,
    /// `llm` and `sql`, each on the cloud's port. Restart it after adding or removing one.
    Serve(Box<Serve>),
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    BrowserSandbox(browser::sandbox::Args),
}

#[derive(clap::Args)]
struct Serve {
    #[command(flatten)]
    files: Files,
    #[command(flatten, next_help_heading = "Browser")]
    browser: browser::Args,
    #[command(flatten, next_help_heading = "LLM")]
    llm: llm::Args,
    #[command(flatten, next_help_heading = "SQL")]
    sql: sql::Args,
}

/// The app's and the local Obelisk's configuration.
#[derive(clap::Args, Clone)]
pub struct Files {
    /// The app.toml whose `[cloud.integrations]` are served; re-read when it changes.
    #[arg(long, default_value = "app.toml")]
    app: PathBuf,
    /// The local Obelisk's server.toml, whose `debug` http_server browser debug sessions reach,
    /// as the cloud's does. A missing file has no debug server.
    #[arg(long, default_value = "server.toml")]
    server_config: PathBuf,
}

/// Becomes true when the services should stop.
pub type Shutdown = tokio::sync::watch::Receiver<bool>;

/// Resolves once shutdown is requested.
pub async fn stopped(shutdown: &mut Shutdown) {
    let _ = shutdown.wait_for(|stop| *stop).await;
}

type Service = Pin<Box<dyn Future<Output = (&'static str, Result<()>)>>>;

fn service(name: &'static str, run: impl Future<Output = Result<()>> + 'static) -> Service {
    Box::pin(async move { (name, run.await) })
}

async fn serve(args: Serve) -> Result<()> {
    let app = std::fs::read_to_string(&args.files.app)
        .with_context(|| format!("Cannot read {}", args.files.app.display()))?;
    let types = integration_types(&app)?;
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let mut services = FuturesUnordered::<Service>::new();
    for kind in &types {
        match kind.as_str() {
            "browser" => services.push(service(
                "browser",
                browser::run(args.browser.clone(), args.files.clone(), shutdown.clone()),
            )),
            "llm" => services.push(service("llm", llm::run(args.llm.clone(), shutdown.clone()))),
            "sql" => services.push(service(
                "sql",
                sql::run(args.sql.clone(), args.files.clone(), shutdown.clone()),
            )),
            other => tracing::warn!("The `{other}` integration is not served locally"),
        }
    }
    if services.is_empty() {
        bail!(
            "No browser, llm or sql integration in {}",
            args.files.app.display()
        );
    }
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let first = tokio::select! {
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = terminate.recv() => Ok(()),
        Some((name, result)) = services.next() => match result {
            Ok(()) => Err(anyhow::anyhow!("The {name} integration stopped")),
            Err(err) => Err(err.context(format!("The {name} integration failed"))),
        },
    };
    let _ = stop.send(true);
    while let Some((name, result)) = services.next().await {
        if let Err(err) = result {
            tracing::error!("The {name} integration failed while stopping: {err:#}");
        }
    }
    first
}

/// The `type` of each `[cloud.integrations.<name>]` table.
fn integration_types(app: &str) -> Result<BTreeSet<String>> {
    let app: toml::Table = toml::from_str(app).context("Invalid app.toml")?;
    let Some(integrations) = app
        .get("cloud")
        .and_then(|cloud| cloud.get("integrations"))
        .and_then(toml::Value::as_table)
    else {
        return Ok(BTreeSet::new());
    };
    integrations
        .iter()
        .map(|(name, integration)| {
            integration
                .get("type")
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
                .with_context(|| format!("Cloud integration `{name}` has no type"))
        })
        .collect()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    match Cli::parse().command {
        Command::Serve(args) => serve(*args).await,
        #[cfg(target_os = "linux")]
        Command::BrowserSandbox(args) => std::process::exit(browser::sandbox::run(args).await?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli() {
        use clap::CommandFactory as _;
        Cli::command().debug_assert();
    }

    #[test]
    fn integration_types_of_app_toml() {
        let app = r#"
            app_name = "a"
            [cloud.integrations]
            llm = { type = "llm", env = "LLM_BASE_URL" }
            db = { type = "sql", env = "DATABASE_URL" }
            github = { type = "github", env = "GITHUB_URL" }
        "#;
        assert_eq!(
            integration_types(app).unwrap(),
            BTreeSet::from(["github".into(), "llm".into(), "sql".into()])
        );
        assert!(integration_types("app_name = \"a\"").unwrap().is_empty());
    }
}
