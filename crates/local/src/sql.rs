//! The SQL integration: the cloud's Hrana service over a local SQLite file.
use crate::{Files, Shutdown, stopped};
use anyhow::{Context as _, Result};
use obelisknet_sql::policy::{self, Integration};
use obelisknet_sql::{Database, Options};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

/// How often app.toml and the migrations are checked for changes.
const RELOAD: Duration = Duration::from_secs(1);

#[derive(clap::Args, Clone)]
#[group(id = "sql")]
pub struct Args {
    /// Where the SQL service listens, the cloud's `DATABASE_URL`.
    #[arg(
        long,
        env = "OBELISKNET_LOCAL_SQL_LISTEN",
        default_value = "127.0.0.1:9198"
    )]
    sql_listen: SocketAddr,
    /// The database file; defaults to where `obelisk cloud app db pull --sql` restores the app's.
    #[arg(long, env = "OBELISKNET_LOCAL_SQL_DB")]
    db: Option<PathBuf>,
    /// Caps the database size in pages of 4 KiB, as the cloud's plan does.
    #[arg(long)]
    max_page_count: Option<u64>,
}

/// Serves the database until `shutdown`, applying app.toml's migrations at start and whenever
/// they change.
pub async fn run(args: Args, files: Files, mut shutdown: Shutdown) -> Result<()> {
    let app_text = std::fs::read_to_string(&files.app)
        .with_context(|| format!("Cannot read {}", files.app.display()))?;
    let path = match &args.db {
        Some(path) => path.clone(),
        None => default_path(&app_text)?,
    };
    let mut options = Options::new(&path);
    options.max_page_count = args.max_page_count;
    let db = Database::open(options, None)?;
    // Migrations come first, as in the cloud, where they run before Obelisk starts.
    let mut applied = None;
    reload(&files.app, &db, &mut applied).await?;
    let listener = tokio::net::TcpListener::bind(args.sql_listen)
        .await
        .with_context(|| format!("Cannot listen on {}", args.sql_listen))?;
    tracing::info!(
        "Serving {} on http://{}, Studio at http://{}/studio/",
        path.display(),
        args.sql_listen,
        args.sql_listen
    );
    let mut served = tokio::spawn(obelisknet_sql::serve(listener, db.clone()));
    loop {
        tokio::select! {
            () = stopped(&mut shutdown) => {
                served.abort();
                return Ok(());
            }
            result = &mut served => return result?,
            () = tokio::time::sleep(RELOAD) => {
                if let Err(err) = reload(&files.app, &db, &mut applied).await {
                    tracing::error!("{err:#}");
                }
            }
        }
    }
}

/// `<data dir>/apps/<app_name>/sql/app.sqlite`, the default of `cloud app db pull --sql`.
fn default_path(app_text: &str) -> Result<PathBuf> {
    let app: toml::Table = toml::from_str(app_text).context("Invalid app.toml")?;
    let name = app
        .get("app_name")
        .and_then(|name| name.as_str())
        .context("app.toml has no app_name; pass --db")?;
    let dirs = directories::ProjectDirs::from("", "obelisk", "obelisk")
        .context("Cannot determine the data directory; pass --db")?;
    Ok(dirs
        .data_dir()
        .join("apps")
        .join(name)
        .join("sql/app.sqlite"))
}

/// What the migrations were last read from: app.toml and the migration files.
type Inputs = (String, BTreeMap<String, String>);

/// Applies the migrations when app.toml or a migration file changed since `applied`.
async fn reload(
    app: &Path,
    db: &std::sync::Arc<Database>,
    applied: &mut Option<Inputs>,
) -> Result<()> {
    let app_text =
        std::fs::read_to_string(app).with_context(|| format!("Cannot read {}", app.display()))?;
    let integration = integration(&app_text)?;
    let dir = integration
        .as_ref()
        .and_then(|integration| integration.migrations.clone());
    let files = match &dir {
        Some(dir) => read_files(&app.parent().unwrap_or(Path::new("")).join(dir), dir)?,
        None => BTreeMap::new(),
    };
    let inputs = (app_text, files);
    if applied.as_ref() == Some(&inputs) {
        return Ok(());
    }
    // A failed attempt is not retried until something changes.
    let files = &applied.insert(inputs).1;
    let Some(integration) = integration else {
        tracing::warn!("No sql integration in {}", app.display());
        return Ok(());
    };
    let migrations = match &dir {
        Some(dir) => policy::migrations(dir, files)?,
        None => Vec::new(),
    };
    let known = migrations.len();
    let ran = db.migrate(migrations).await.with_context(|| {
        format!(
            "Migrations of integration `{}` failed; an edited applied migration needs a fresh database, so delete {}",
            integration.name,
            db.path().display()
        )
    })?;
    if ran.is_empty() {
        tracing::info!(
            "All {known} migrations of `{}` are applied",
            integration.name
        );
    } else {
        tracing::info!("Applied {}", ran.join(", "));
    }
    Ok(())
}

fn integration(app_text: &str) -> Result<Option<Integration>> {
    let app: toml::Table = toml::from_str(app_text).context("Invalid app.toml")?;
    policy::integration(&serde_json::to_value(app)?)
}

/// The files directly in `path`, keyed `<dir>/<name>` as `policy::migrations` expects.
fn read_files(path: &Path, dir: &str) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    for entry in
        std::fs::read_dir(path).with_context(|| format!("Cannot read {}", path.display()))?
    {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            let text = std::fs::read_to_string(entry.path())
                .with_context(|| format!("Cannot read {}", entry.path().display()))?;
            files.insert(
                format!("{dir}/{}", entry.file_name().to_string_lossy()),
                text,
            );
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_follow_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.toml");
        std::fs::write(
            &app,
            "app_name = \"a\"\n[cloud.integrations.db]\ntype = \"sql\"\nenv = \"DATABASE_URL\"\nmigrations = { dir = \"db/migrations\" }\n",
        )
        .unwrap();
        let migrations = dir.path().join("db/migrations");
        std::fs::create_dir_all(&migrations).unwrap();
        std::fs::write(migrations.join("V1__users.sql"), "CREATE TABLE users(id);").unwrap();
        let db = Database::open(Options::new(dir.path().join("app.sqlite")), None).unwrap();
        let mut applied = None;
        reload(&app, &db, &mut applied).await.unwrap();
        std::fs::write(
            migrations.join("V2__name.sql"),
            "ALTER TABLE users ADD name;",
        )
        .unwrap();
        reload(&app, &db, &mut applied).await.unwrap();
        std::fs::write(
            migrations.join("V1__users.sql"),
            "CREATE TABLE users(id, x);",
        )
        .unwrap();
        let err = format!("{:#}", reload(&app, &db, &mut applied).await.unwrap_err());
        assert!(err.contains("delete"), "{err}");
        // An unchanged failure is reported once.
        reload(&app, &db, &mut applied).await.unwrap();
    }
}
